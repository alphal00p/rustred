//! vk5l-physrun level 2: the trace ops of a recorded request spilled to a
//! file as they are recorded (append-only, 8 B per op), and read back by
//! mmap for the replay, so that the forward pass and the replay hold no
//! in-memory copy of the trace. `RUSTRED_TRACE_SPILL_DIR=<dir>` enables it
//! (recorded requests on the sequential or pipelined scheduler, without
//! tail rewrites or layered mode);
//! the directory must be off snapshotted file systems (e.g. /common).
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

use super::{Op, error};
use crate::reduction::ReductionError;

/// Review B2: an I/O failure of the trace spill (directory, file, flush, open, map; write and sync go through
/// [`Spill::fail`]) is a storage stop for batch callers ([`super::super::resume::storage_stop`]), which leave the
/// request retryable instead of recording its error; the error itself is unchanged.
fn storage(detail: impl Into<String>) -> ReductionError {
    let detail = detail.into();
    super::super::resume::storage_stop(&detail);
    error(detail)
}

/// Ops flushed per block (64 MB; `RUSTRED_TRACE_SPILL_BLOCK_OPS` for tests).
pub(super) fn block_ops() -> usize {
    static BLOCK: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BLOCK.get_or_init(|| {
        std::env::var("RUSTRED_TRACE_SPILL_BLOCK_OPS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&n| n > 0)
            .unwrap_or(8 << 20)
    })
}

pub(super) fn spill_dir() -> Option<PathBuf> {
    std::env::var_os("RUSTRED_TRACE_SPILL_DIR").map(PathBuf::from)
}

/// The writer of one request's spill file, created at the first flush and
/// removed when dropped unflushed or when its mapping is dropped.
pub(super) struct Spill {
    dir: PathBuf,
    file: Option<(File, PathBuf)>,
    pub flushed: usize,
    /// Resume mode: the file is the request's `ops.bin` and is kept.
    keep: bool,
    /// Whether `file` is open for writing. A resumed trace that already holds
    /// exactly the saved ops is opened read-only (GPFS: an `O_RDWR` handle or
    /// a same-length `ftruncate` on the node of the main job makes the
    /// read-only openers on other nodes, e.g. sampled shards, revoke its
    /// tokens and drop its page cache); the first append reopens it for
    /// writing (`flush`).
    writable: bool,
    /// Resume mode: BLAKE3 of every byte written to `ops.bin` so far (the
    /// prefix a saved state covers), updated at every flush.
    hasher: Option<blake3::Hasher>,
    /// Option D (`RUSTRED_RESUME_VERIFY_THREADS`): the root of a prefix
    /// verified in parallel, while no sequential hasher exists yet.
    verified: Option<[u8; 32]>,
    /// R-B2: the first write or sync error (with the file): every later
    /// flush, sync or finish refuses with it, so a short write can never be
    /// followed by a retried append (a duplicated prefix) that a later state
    /// would publish.
    failed: Option<String>,
}

// R-B2 test hooks: the next flush writes only this many bytes and fails
// (a short write); the next sync fails.
#[cfg(test)]
thread_local! {
    static SHORT_WRITE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static FAIL_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn write_ops(file: &mut File, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(n) = SHORT_WRITE.with(std::cell::Cell::take) {
        file.write_all(&bytes[..n.min(bytes.len())])?;
        return Err(std::io::Error::from_raw_os_error(libc::EFBIG));
    }
    file.write_all(bytes)
}

fn sync_ops(file: &mut File) -> std::io::Result<()> {
    file.flush()?;
    #[cfg(test)]
    if FAIL_SYNC.with(|f| f.replace(false)) {
        return Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
    }
    file.sync_data()
}

/// R-B2: `YYYYMMDDTHHMMSS.nnnnnnnnnZ` (UTC, now): the suffix of a set-aside trace.
fn utc_stamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let (secs, nanos) = (now.as_secs() as i64, now.subsec_nanos());
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // days since 1970-01-01 -> civil date (H. Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}.{nanos:09}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// Bytes of `ops` ops in the spill file.
fn op_bytes(ops: u64) -> u64 {
    ops * std::mem::size_of::<Op>() as u64
}

impl Spill {
    pub(super) fn create(dir: PathBuf) -> Result<Self, ReductionError> {
        Ok(Self {
            dir,
            file: None,
            flushed: 0,
            keep: false,
            writable: false,
            hasher: None,
            verified: None,
            failed: None,
        })
    }

    /// Resume mode: `<dir>/ops.bin`. Fresh (`resume` None): created empty.
    /// Continuing a saved state (`resume` = (ops, digest)): the file must
    /// EXIST and hold at least `ops` ops (a hard error names both lengths: it
    /// is never created or extended, so a missing or short trace can never be
    /// replayed as zero ops); the digest of its first `ops` ops is computed in
    /// one streaming pass and must equal the state's (states of format v1
    /// carry none: length check only, with a warning); then the file is cut
    /// back to exactly `ops` ops (the ops recorded after that save) and the
    /// digest continues from the verified prefix. kept on drop. The file is
    /// opened for writing only to be cut; otherwise it stays read-only until
    /// the first append (GPFS token sharing with read-only shards).
    pub(super) fn at(
        dir: &std::path::Path,
        resume: Option<(u64, Option<[u8; 32]>)>,
    ) -> Result<Self, ReductionError> {
        use std::io::{Read, Seek};
        std::fs::create_dir_all(dir).map_err(|e| error(format!("resume directory: {e}")))?;
        let path = dir.join("ops.bin");
        let Some((ops, digest)) = resume else {
            // 12d2: a trace without a saved state is never truncated silently
            // (it may be a finished record whose state was lost, or another
            // run's). R-B2: no state was ever committed for this request (e.g.
            // its first state write was short), so nothing can continue from
            // the trace: it is set aside as `ops.bin.orphan-<utc>` (kept for
            // inspection) and the request starts afresh.
            // RUSTRED_RESUME_DISCARD_TRACE=1 truncates it instead.
            if let Ok(meta) = std::fs::metadata(&path)
                && meta.len() > 0
                && std::env::var("RUSTRED_RESUME_DISCARD_TRACE").as_deref() != Ok("1")
            {
                let orphan = dir.join(format!("ops.bin.orphan-{}", utc_stamp()));
                if let Err(e) = std::fs::rename(&path, &orphan) {
                    let message = format!(
                        "resume refused: {} holds a trace of {} bytes but there is no saved state, and it cannot \
                         be set aside as {} ({e}); it is kept (remove it, or set RUSTRED_RESUME_DISCARD_TRACE=1, \
                         to start this request from zero)",
                        path.display(),
                        meta.len(),
                        orphan.display()
                    );
                    super::super::resume::storage_stop(&message);
                    return Err(error(message));
                }
                eprintln!(
                    "rustred resume: {} held a trace of {} bytes but no state was ever saved for this request: set \
                     aside as {}; the request starts afresh",
                    path.display(),
                    meta.len(),
                    orphan.display()
                );
            }
            let file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .map_err(|e| error(format!("resume ops file: {e}")))?;
            return Ok(Self {
                dir: dir.to_path_buf(),
                file: Some((file, path)),
                flushed: 0,
                keep: true,
                writable: true,
                hasher: Some(blake3::Hasher::new()),
                verified: None,
                failed: None,
            });
        };
        let needed = op_bytes(ops);
        let have = match std::fs::metadata(&path) {
            Ok(meta) => meta.len(),
            Err(e) => {
                return Err(error(format!(
                    "resume refused: the trace file {} cannot be read ({e}); the saved state needs {needed} bytes \
                     ({ops} ops)",
                    path.display()
                )));
            }
        };
        if have < needed {
            return Err(error(format!(
                "resume refused: the trace file {} holds {have} bytes ({} ops), the saved state needs {needed} bytes \
                 ({ops} ops)",
                path.display(),
                have / std::mem::size_of::<Op>() as u64
            )));
        }
        // A sampled shard (`RUSTRED_SAMPLED_SHARD`) only reads the trace, which
        // several shards may share (a link to one read-only file): it opens it
        // read-only and never cuts it, so it needs exactly the saved ops. A
        // malformed setting is refused before the trace is opened (the
        // request's start refuses it first: `sampled::shard_start`).
        let shard = super::sampled::any_shard().map_err(error)?;
        if shard && have != needed {
            return Err(error(format!(
                "sampled shard refused: the trace file {} holds {have} bytes, the saved state {needed} bytes \
                 ({ops} ops); a shard reads a trace exactly as saved and never cuts it",
                path.display()
            )));
        }
        // GPFS (coordinator 2026-12-13): the trace is opened for writing only
        // when ops recorded after the save must be cut (`have > needed`);
        // a trace that holds exactly the saved ops (every resume of a
        // finished walk) is opened read-only and never truncated, so a main
        // job and its shards (read-only too) share it without revoking each
        // other's tokens. Appends reopen it for writing (`flush`).
        let cut = !shard && have > needed;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(cut)
            .open(&path)
            .map_err(|e| error(format!("resume ops file: {e}")))?;
        // the digest of the prefix the state covers: one streaming pass, or
        // (replay-io-simd-u32, Option D, `RUSTRED_RESUME_VERIFY_THREADS=<n>`
        // above 1) the same BLAKE3 root from subtrees hashed in parallel; the
        // sequential hasher that later appends continue from is then rebuilt
        // only if an append comes (`ensure_hasher`).
        let threads = verify_threads();
        let started = std::time::Instant::now();
        let (hasher, verified) = if threads > 1 {
            let root = parallel_digest(&file, needed, threads)
                .map_err(|e| error(format!("resume ops read: {e}")))?;
            (None, Some(root))
        } else {
            let mut hasher = blake3::Hasher::new();
            let mut buffer = vec![0u8; 16 << 20];
            let mut left = needed;
            while left > 0 {
                let n = (left as usize).min(buffer.len());
                file.read_exact(&mut buffer[..n])
                    .map_err(|e| error(format!("resume ops read: {e}")))?;
                hasher.update(&buffer[..n]);
                left -= n as u64;
            }
            (Some(hasher), None)
        };
        if verify_log() {
            eprintln!(
                "rustred resume: trace digest of {} ({needed} bytes) computed in {:.2} s ({} thread{})",
                path.display(),
                started.elapsed().as_secs_f64(),
                threads,
                if threads == 1 { "" } else { "s" }
            );
        }
        let got_root = |hasher: &Option<blake3::Hasher>| match (hasher, verified) {
            (Some(hasher), _) => hasher.finalize(),
            (None, Some(root)) => root,
            (None, None) => unreachable!("a digest is computed"),
        };
        match digest {
            Some(want) => {
                let got = got_root(&hasher);
                if got.as_bytes() != &want {
                    return Err(error(format!(
                        "resume refused: the first {ops} ops of {} do not match the saved state (trace digest {} \
                         expected, {} found)",
                        path.display(),
                        blake3::Hash::from(want).to_hex(),
                        got.to_hex()
                    )));
                }
            }
            None => eprintln!(
                "rustred resume: WARNING: state without a trace digest (format v1): only the length of {} was \
                 checked ({have} bytes >= {needed}); its content is NOT verified",
                path.display()
            ),
        }
        if cut {
            file.set_len(needed)
                .and_then(|()| file.sync_all())
                .map_err(|e| error(format!("resume ops cut: {e}")))?;
            // the cut is durable; the trace is kept open read-only like an
            // uncut one until an append comes
            file = std::fs::File::open(&path)
                .map_err(|e| error(format!("resume ops file: {e}")))?;
        }
        file.seek(std::io::SeekFrom::End(0))
            .map_err(|e| error(format!("resume ops seek: {e}")))?;
        if ops_io() != OpsIo::Mmap {
            // Option B: the verifying pass leaves no page cache behind
            advise_dontneed(&file, None, 0, needed);
        }
        let verified = match (&hasher, verified) {
            (None, Some(root)) => Some(*root.as_bytes()),
            _ => None,
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            file: Some((file, path)),
            flushed: ops as usize,
            keep: true,
            writable: false,
            hasher,
            verified,
            failed: None,
        })
    }

    /// Resume mode: the digest of every op written so far.
    pub(super) fn digest(&self) -> Option<[u8; 32]> {
        match &self.hasher {
            Some(h) => Some(*h.finalize().as_bytes()),
            // verified in parallel, nothing appended since
            None => self.verified,
        }
    }

    /// Option D: a prefix verified in parallel has no sequential hasher; the
    /// first append rebuilds it from the file (one sequential pass, as the
    /// verification without the parallel switch), checked against the
    /// verified root.
    fn ensure_hasher(&mut self) -> Result<(), ReductionError> {
        let Some(root) = self.verified else {
            return Ok(());
        };
        if self.hasher.is_some() {
            return Ok(());
        }
        use std::os::unix::fs::FileExt;
        let (file, path) = self.file.as_ref().expect("a verified trace has its file");
        let needed = op_bytes(self.flushed as u64);
        let mut hasher = blake3::Hasher::new();
        let mut buffer = vec![0u8; 16 << 20];
        let mut offset = 0u64;
        while offset < needed {
            let n = ((needed - offset) as usize).min(buffer.len());
            file.read_exact_at(&mut buffer[..n], offset)
                .map_err(|e| error(format!("resume ops read ({}): {e}", path.display())))?;
            hasher.update(&buffer[..n]);
            offset += n as u64;
        }
        if hasher.finalize().as_bytes() != &root {
            return Err(error(format!(
                "resume refused: {} changed after its verification",
                path.display()
            )));
        }
        self.hasher = Some(hasher);
        Ok(())
    }

    /// R-B2: refuse with the first earlier write or sync error.
    fn check_failed(&self) -> Result<(), ReductionError> {
        match &self.failed {
            Some(message) => Err(error(format!(
                "{message} (earlier error; the trace is not appended to again)"
            ))),
            None => Ok(()),
        }
    }

    /// R-B2: record a write or sync error on the spill file and return it
    /// (marked as a storage stop for batch callers).
    fn fail(&mut self, what: &str, e: &std::io::Error) -> ReductionError {
        let path = self
            .file
            .as_ref()
            .map_or_else(|| self.dir.clone(), |(_, path)| path.clone());
        let message = format!("trace spill {what} of {} failed: {e}", path.display());
        // a kept trace that no saved state covers yet is emptied (best
        // effort), so that a restart starts the request afresh instead of
        // refusing a trace without a state
        if self.keep
            && self.writable
            && !self.dir.join("state.bin").exists()
            && let Some((file, _)) = &self.file
        {
            let _ = file.set_len(0);
        }
        super::super::resume::storage_stop(&message);
        self.failed = Some(message.clone());
        error(message)
    }

    /// Append `ops` and clear them. A failed (or short) write cuts the file
    /// back to the ops flushed before it (best effort) and fails this spill
    /// for good: nothing is appended after a partial write.
    pub(super) fn flush(&mut self, ops: &mut Vec<Op>) -> Result<(), ReductionError> {
        self.check_failed()?;
        if ops.is_empty() {
            return Ok(());
        }
        self.ensure_hasher()?;
        if self.file.is_none() {
            std::fs::create_dir_all(&self.dir)
                .map_err(|e| storage(format!("trace spill directory: {e}")))?;
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = self.dir.join(format!("ops-{}-{n}.bin", std::process::id()));
            let file =
                File::create(&path).map_err(|e| storage(format!("trace spill file: {e}")))?;
            self.file = Some((file, path));
            self.writable = true;
        }
        if !self.writable {
            self.reopen_for_appends()?;
        }
        let (file, _) = self.file.as_mut().expect("spill file");
        // SAFETY: Op is repr(C) of two u32 (8 bytes, no padding).
        let bytes = unsafe {
            std::slice::from_raw_parts(
                ops.as_ptr().cast::<u8>(),
                ops.len() * std::mem::size_of::<Op>(),
            )
        };
        if let Err(e) = write_ops(file, bytes) {
            use std::io::Seek;
            let before = op_bytes(self.flushed as u64);
            let _ = file
                .set_len(before)
                .and_then(|()| file.seek(std::io::SeekFrom::Start(before)));
            return Err(self.fail("write", &e));
        }
        if let Some(hasher) = &mut self.hasher {
            hasher.update(bytes);
        }
        self.flushed += ops.len();
        ops.clear();
        Ok(())
    }

    /// A resumed trace opened read-only (`at`): reopened for writing at its
    /// first append, positioned at its end, which must still be exactly the
    /// ops verified or flushed so far (another writer would make the append
    /// land elsewhere: refused). A sampled shard never appends (refused).
    fn reopen_for_appends(&mut self) -> Result<(), ReductionError> {
        use std::io::Seek;
        let (_, path) = self.file.as_ref().expect("a resumed trace has its file");
        let path = path.clone();
        if super::sampled::any_shard().unwrap_or(true) {
            return Err(error(format!(
                "sampled shard: the trace {} is read-only and is never appended to",
                path.display()
            )));
        }
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| storage(format!("trace reopen for appends ({}): {e}", path.display())))?;
        let end = file
            .seek(std::io::SeekFrom::End(0))
            .map_err(|e| storage(format!("trace seek ({}): {e}", path.display())))?;
        let want = op_bytes(self.flushed as u64);
        if end != want {
            return Err(storage(format!(
                "trace {} changed while it was open read-only: {end} bytes, {want} expected; not appended to",
                path.display()
            )));
        }
        self.file = Some((file, path));
        self.writable = true;
        Ok(())
    }

    /// 12d2: the request directory when this is a kept (resume) trace.
    pub(super) fn kept_dir(&self) -> Option<PathBuf> {
        self.keep.then(|| self.dir.clone())
    }

    /// Make the written ops durable (resume checkpoints).
    /// A failed sync fails this spill for good (the page cache state after a
    /// failed fdatasync is unknown: never retried).
    pub(super) fn sync(&mut self) -> Result<(), ReductionError> {
        self.check_failed()?;
        // a read-only trace holds nothing unwritten (its ops were durable
        // before it was opened)
        if let Some((file, _)) = &mut self.file
            && self.writable
            && let Err(e) = sync_ops(file)
        {
            return Err(self.fail("sync", &e));
        }
        Ok(())
    }

    /// The whole trace: the rest appended and the file mapped (or the rest
    /// itself when nothing was ever flushed).
    pub(super) fn finish(mut self, rest: &mut Vec<Op>) -> Result<OpStore, ReductionError> {
        self.check_failed()?;
        if self.file.is_none() || (self.keep && self.flushed == 0 && rest.len() < block_ops()) {
            // a kept (resume) file stays: its request removes it with the state
            if let Some((_, path)) = self.file.take()
                && !self.keep
            {
                let _ = std::fs::remove_file(path);
            }
            return Ok(OpStore::from(std::mem::take(rest)));
        }
        self.flush(rest)?;
        *rest = Vec::new();
        // Option D: a kept trace's digest binds the window cache beside it
        let digest = if self.keep { self.digest() } else { None };
        let (mut file, path) = self.file.take().expect("spill file");
        file.flush()
            .map_err(|e| storage(format!("trace spill flush: {e}")))?;
        drop(file);
        OpStore::map(path, self.flushed, self.keep, digest)
    }
}

impl Drop for Spill {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Some((_, path)) = self.file.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The ops of a trace: in memory, or a read-only mapping of a spill file.
pub(super) enum OpStore {
    Memory(Vec<Op>),
    Mapped {
        ptr: *const Op,
        len: usize,
        path: PathBuf,
        /// 12d2: a resume trace, removed by its request once the result
        /// exists (never by the replay that maps it).
        keep: bool,
        /// Option B: the file stays open for the block readers (`pread`,
        /// `posix_fadvise`).
        file: File,
        /// Option D: the BLAKE3 digest of a kept trace (the saved state's
        /// trace digest), which binds the window cache beside it.
        digest: Option<[u8; 32]>,
        /// Option B: the positions of the replays reading the trace now, and
        /// how far behind all of them the pages were released.
        readers: std::sync::Mutex<Readers>,
    },
}

// SAFETY: the mapping is read-only and lives as long as the store.
unsafe impl Send for OpStore {}
unsafe impl Sync for OpStore {}

impl OpStore {
    fn map(
        path: PathBuf,
        len: usize,
        keep: bool,
        digest: Option<[u8; 32]>,
    ) -> Result<Self, ReductionError> {
        if len == 0 {
            if !keep {
                let _ = std::fs::remove_file(&path);
            }
            return Ok(Self::Memory(Vec::new()));
        }
        let file = File::open(&path).map_err(|e| storage(format!("trace spill open: {e}")))?;
        let bytes = len * std::mem::size_of::<Op>();
        use std::os::fd::AsRawFd;
        // SAFETY: a fresh read-only private mapping of a file we wrote.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                bytes,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(storage("trace spill mmap failed"));
        }
        unsafe { libc::madvise(ptr, bytes, libc::MADV_SEQUENTIAL) };
        #[cfg(not(target_vendor = "apple"))]
        if ops_io() == OpsIo::Stream {
            // the block readers read the file sequentially with pread
            unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
        }
        Ok(Self::Mapped {
            ptr: ptr.cast::<Op>(),
            len,
            path,
            keep,
            file,
            digest,
            readers: std::sync::Mutex::new(Readers::default()),
        })
    }

    /// Option D: the request directory and trace digest of a kept (resume)
    /// trace, where its window cache lives.
    pub(super) fn cache_binding(&self) -> Option<(PathBuf, [u8; 32])> {
        match self {
            Self::Mapped {
                path,
                keep: true,
                digest: Some(digest),
                ..
            } => Some((path.parent()?.to_path_buf(), *digest)),
            _ => None,
        }
    }

    /// Option B: release every page of the trace (mapping and page cache)
    /// unless the mmap mode is in force (after a whole pass that is not the
    /// replay's, e.g. the window plan).
    pub(super) fn release_all(&self) {
        if let Self::Mapped {
            ptr, len, file, ..
        } = self
            && ops_io() != OpsIo::Mmap
        {
            advise_dontneed(file, Some(*ptr), 0, op_bytes(*len as u64));
        }
    }

    /// A sequential reader of the ops in blocks of `block` ops (Option B):
    /// slices of the memory or the mapping (`mmap`), the same with the pages
    /// behind the slowest reader released (`dontneed`), or `pread` into a
    /// buffer of its own (`stream`).
    pub(super) fn reader(&self, io: OpsIo, block: usize) -> OpReader<'_> {
        let id = match self {
            Self::Mapped { readers, .. } if io != OpsIo::Mmap => Some(
                readers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .register(),
            ),
            _ => None,
        };
        OpReader {
            store: self,
            io,
            block: block.max(1),
            position: 0,
            buffer: Vec::new(),
            id,
        }
    }

    /// Option B: reader `id` is at op `position`; release the pages behind
    /// every reader once they lie at least `ADVISE_OPS` ops behind.
    fn reached(&self, id: u64, position: usize) {
        let Self::Mapped {
            ptr,
            file,
            readers,
            ..
        } = self
        else {
            return;
        };
        let release = readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reached(id, position);
        if let Some((from, to)) = release {
            advise_dontneed(file, Some(*ptr), op_bytes(from as u64), op_bytes(to as u64));
        }
    }

    fn leave(&self, id: u64) {
        if let Self::Mapped { readers, .. } = self {
            readers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .leave(id);
        }
    }
}

impl Drop for OpStore {
    fn drop(&mut self) {
        if let Self::Mapped {
            ptr,
            len,
            path,
            keep,
            ..
        } = self
        {
            unsafe { libc::munmap((*ptr).cast_mut().cast(), *len * std::mem::size_of::<Op>()) };
            if !*keep {
                let _ = std::fs::remove_file(&*path);
            }
        }
    }
}

/// replay-io-simd-u32, Option B: how a replay reads a spilled trace
/// (`RUSTRED_REPLAY_OPS_IO`, checked in `switches.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpsIo {
    /// The read-only mapping, as before (the default).
    Mmap,
    /// The mapping, with the pages behind the slowest replay released
    /// (`MADV_DONTNEED` on the mapping, `POSIX_FADV_DONTNEED` on the file).
    DontNeed,
    /// No mapping in the replay: sequential `pread` of blocks into a buffer
    /// of the replay's own (readahead asked one block ahead), and the page
    /// cache behind the slowest replay released.
    Stream,
}

impl OpsIo {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "mmap" => Some(Self::Mmap),
            "dontneed" => Some(Self::DontNeed),
            "stream" => Some(Self::Stream),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Mmap => "mmap",
            Self::DontNeed => "dontneed",
            Self::Stream => "stream",
        }
    }
}

/// `RUSTRED_REPLAY_OPS_IO` (unset: `mmap`; a malformed value is refused at
/// the request's start by `switches.rs`).
pub(crate) fn ops_io() -> OpsIo {
    static IO: std::sync::OnceLock<OpsIo> = std::sync::OnceLock::new();
    *IO.get_or_init(|| {
        std::env::var("RUSTRED_REPLAY_OPS_IO")
            .ok()
            .and_then(|text| OpsIo::parse(text.trim()))
            .unwrap_or(OpsIo::Mmap)
    })
}

/// Option B: ops between two page releases of the readers (128 MB).
const ADVISE_OPS: usize = 16 << 20;

/// Option B: the replays reading one trace now (by id) and the op below
/// which its pages were released.
#[derive(Default)]
pub(super) struct Readers {
    next: u64,
    positions: std::collections::BTreeMap<u64, usize>,
    released: usize,
}

impl Readers {
    fn register(&mut self) -> u64 {
        let id = self.next;
        self.next += 1;
        self.positions.insert(id, 0);
        // a new reader starts at op 0: pages before the mark are read again
        self.released = 0;
        id
    }

    /// The op range to release once every reader is past it.
    fn reached(&mut self, id: u64, position: usize) -> Option<(usize, usize)> {
        if let Some(at) = self.positions.get_mut(&id) {
            *at = position;
        }
        let slowest = self.positions.values().copied().min()?;
        if slowest >= self.released + ADVISE_OPS {
            let range = (self.released, slowest);
            self.released = slowest;
            Some(range)
        } else {
            None
        }
    }

    fn leave(&mut self, id: u64) {
        self.positions.remove(&id);
    }
}

/// Option B: release the bytes `[from, to)` of a trace: the whole pages of
/// the mapping (if any) and the file's page cache.
pub(super) fn advise_dontneed(file: &File, map: Option<*const Op>, from: u64, to: u64) {
    #[cfg(target_vendor = "apple")]
    let _ = file;
    #[cfg(not(target_vendor = "apple"))]
    use std::os::fd::AsRawFd;
    if to <= from {
        return;
    }
    let page = 4096u64;
    if let Some(map) = map {
        let start = from.div_ceil(page) * page;
        let end = to / page * page;
        if end > start {
            // SAFETY: the range lies inside the live read-only mapping; a
            // released page of a file mapping is read again on its next use.
            unsafe {
                libc::madvise(
                    (map as *const u8).add(start as usize).cast_mut().cast(),
                    (end - start) as usize,
                    libc::MADV_DONTNEED,
                )
            };
        }
    }
    #[cfg(not(target_vendor = "apple"))]
    unsafe {
        libc::posix_fadvise(
            file.as_raw_fd(),
            from as libc::off_t,
            (to - from) as libc::off_t,
            libc::POSIX_FADV_DONTNEED,
        )
    };
}

/// Option B: the ops of a trace in blocks, in order (see [`OpStore::reader`]).
pub(super) struct OpReader<'s> {
    store: &'s OpStore,
    io: OpsIo,
    block: usize,
    position: usize,
    buffer: Vec<Op>,
    /// Registered with the store's readers (`dontneed`, `stream`).
    id: Option<u64>,
}

impl OpReader<'_> {
    /// Ops read so far.
    pub(super) fn position(&self) -> usize {
        self.position
    }

    /// The next block (`None` at the end).
    pub(super) fn next_block(&mut self) -> std::io::Result<Option<&[Op]>> {
        if let Some(id) = self.id {
            self.store.reached(id, self.position);
        }
        let total = self.store.len();
        if self.position >= total {
            return Ok(None);
        }
        let from = self.position;
        let to = (from + self.block).min(total);
        self.position = to;
        match (self.store, self.io) {
            (OpStore::Mapped { file, len, .. }, OpsIo::Stream) => {
                use std::os::fd::AsRawFd;
                use std::os::unix::fs::FileExt;
                self.buffer.resize(to - from, Op::bare(super::OpTag::Pop, 0));
                // SAFETY: Op is repr(C) of two u32: every byte pattern is an
                // Op, and the buffer holds exactly `to - from` of them.
                let bytes = unsafe {
                    std::slice::from_raw_parts_mut(
                        self.buffer.as_mut_ptr().cast::<u8>(),
                        (to - from) * std::mem::size_of::<Op>(),
                    )
                };
                file.read_exact_at(bytes, op_bytes(from as u64))?;
                // readahead of the next block while this one is replayed
                #[cfg(not(target_vendor = "apple"))]
                let next = (to + self.block).min(*len);
                #[cfg(not(target_vendor = "apple"))]
                if next > to {
                    unsafe {
                        libc::posix_fadvise(
                            file.as_raw_fd(),
                            op_bytes(to as u64) as libc::off_t,
                            op_bytes((next - to) as u64) as libc::off_t,
                            libc::POSIX_FADV_WILLNEED,
                        )
                    };
                }
                Ok(Some(&self.buffer))
            }
            _ => Ok(Some(&self.store[from..to])),
        }
    }
}

impl Drop for OpReader<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.store.leave(id);
        }
    }
}

/// Option D: `RUSTRED_RESUME_VERIFY_THREADS=<n>` (unset or 1: the one
/// sequential pass).
pub(crate) fn verify_threads() -> usize {
    #[cfg(test)]
    if let Some(n) = VERIFY_TEST.with(std::cell::Cell::get) {
        return n;
    }
    std::env::var("RUSTRED_RESUME_VERIFY_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1)
}

#[cfg(test)]
thread_local! {
    /// Tests: the verifying threads of this thread's resumes.
    static VERIFY_TEST: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// `RUSTRED_RESUME_VERIFY_LOG=1`: one line with the verification's time.
fn verify_log() -> bool {
    std::env::var("RUSTRED_RESUME_VERIFY_LOG").is_ok_and(|v| v == "1")
}

/// Option D: the BLAKE3 root of the first `len` bytes of `file`, from
/// subtrees hashed by `threads` threads, each reading its own range with
/// `pread` (the tree of BLAKE3 section 2.1: a subtree's left part is the
/// largest power of two of chunks below its length, `hazmat::left_subtree_len`).
/// Equal to the sequential digest (tested on lengths around chunk and
/// subtree boundaries).
pub(crate) fn parallel_digest(file: &File, len: u64, threads: usize) -> std::io::Result<blake3::Hash> {
    // Subtrees at most 16 MB long are hashed by one thread in one read.
    parallel_digest_with(file, len, threads, 16 << 20)
}

/// [`parallel_digest`] with leaves of at most `leaf` bytes (tests).
fn parallel_digest_with(file: &File, len: u64, threads: usize, leaf: u64) -> std::io::Result<blake3::Hash> {
    use blake3::hazmat::{HasherExt, Mode, left_subtree_len, merge_subtrees_non_root, merge_subtrees_root};
    use std::os::unix::fs::FileExt;
    fn subtree(file: &File, offset: u64, len: u64, leaf: u64) -> std::io::Result<blake3::hazmat::ChainingValue> {
        if len <= leaf || len <= blake3::CHUNK_LEN as u64 {
            let mut buffer = vec![0u8; len as usize];
            file.read_exact_at(&mut buffer, offset)?;
            return Ok(blake3::Hasher::new()
                .set_input_offset(offset)
                .update(&buffer)
                .finalize_non_root());
        }
        let left = left_subtree_len(len);
        let (a, b) = rayon::join(
            || subtree(file, offset, left, leaf),
            || subtree(file, offset + left, len - left, leaf),
        );
        Ok(merge_subtrees_non_root(&a?, &b?, Mode::Hash))
    }
    if len <= blake3::CHUNK_LEN as u64 {
        let mut buffer = vec![0u8; len as usize];
        file.read_exact_at(&mut buffer, 0)?;
        return Ok(blake3::hash(&buffer));
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .thread_name(|index| format!("rustred-verify-{index}"))
        .build()
        .map_err(std::io::Error::other)?;
    pool.install(|| {
        let left = left_subtree_len(len);
        let (a, b) = rayon::join(
            || subtree(file, 0, left, leaf),
            || subtree(file, left, len - left, leaf),
        );
        Ok(merge_subtrees_root(&a?, &b?, Mode::Hash))
    })
}

impl OpStore {
    /// batch 12t: mutable ops (the t-adic replay re-points the recorded input
    /// ops per weight vector); a mapped store is first copied into memory
    /// (the mapping and its spill file are released).
    pub(super) fn to_mut(&mut self) -> &mut Vec<Op> {
        if let Self::Mapped { .. } = self {
            let ops: Vec<Op> = std::ops::Deref::deref(self).to_vec();
            *self = Self::Memory(ops);
        }
        match self {
            Self::Memory(ops) => ops,
            Self::Mapped { .. } => unreachable!("copied into memory above"),
        }
    }
}

impl std::ops::Deref for OpStore {
    type Target = [Op];
    fn deref(&self) -> &[Op] {
        match self {
            Self::Memory(ops) => ops,
            // SAFETY: `len` ops are mapped at `ptr` for the life of `self`.
            Self::Mapped { ptr, len, .. } => unsafe { std::slice::from_raw_parts(*ptr, *len) },
        }
    }
}

impl<'a> IntoIterator for &'a OpStore {
    type Item = &'a Op;
    type IntoIter = std::slice::Iter<'a, Op>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl From<Vec<Op>> for OpStore {
    fn from(ops: Vec<Op>) -> Self {
        Self::Memory(ops)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{CoefRef, Op, OpTag};
    use super::*;

    /// replay-io-simd-u32 Option D: the parallel BLAKE3 root equals the
    /// sequential hash at lengths around chunk (1 KiB) and subtree
    /// boundaries, for leaves of one chunk up to the whole input and 1 to 8
    /// threads.
    #[test]
    fn the_parallel_digest_equals_the_sequential_hash_at_every_boundary() {
        use rand::{RngCore, SeedableRng, rngs::StdRng};
        let dir = std::env::temp_dir().join(format!("rustred-pdigest-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.bin");
        let mut data = vec![0u8; 300_000];
        StdRng::seed_from_u64(3).fill_bytes(&mut data);
        std::fs::write(&path, &data).unwrap();
        let file = File::open(&path).unwrap();
        for len in [
            0usize, 1, 1023, 1024, 1025, 2047, 2048, 2049, 3072, 4095, 4096, 4097, 8193, 65_536,
            65_536 + 1024 + 3, 131_072, 262_143, 300_000,
        ] {
            let want = blake3::hash(&data[..len]);
            for leaf in [1024u64, 4096, 65_536, 1 << 24] {
                for threads in [1, 3, 8] {
                    let got = parallel_digest_with(&file, len as u64, threads, leaf).unwrap();
                    assert_eq!(got, want, "len {len}, leaf {leaf}, threads {threads}");
                }
            }
        }
        assert!(parallel_digest(&file, 400_000, 2).is_err(), "a short file is an error");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Option D: a resume verified with several threads accepts the intact
    /// trace, refuses one flipped byte, and appends continue the digest (the
    /// sequential hasher is rebuilt at the first flush).
    #[test]
    fn a_parallel_verified_resume_refuses_a_flipped_byte_and_continues_the_digest() {
        let root = std::env::temp_dir().join(format!("rustred-pverify-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ops = |from: u32, n: u32| -> Vec<Op> {
            (from..from + n)
                .map(|i| Op::new(OpTag::Add, i % 5, CoefRef(i)))
                .collect()
        };
        let mut spill = Spill::at(&root, None).unwrap();
        let mut buffer = ops(0, 5000);
        spill.flush(&mut buffer).unwrap();
        spill.sync().unwrap();
        let (saved, digest) = (spill.flushed as u64, spill.digest().unwrap());
        drop(spill);
        let path = root.join("ops.bin");
        let original = std::fs::read(&path).unwrap();
        VERIFY_TEST.with(|n| n.set(Some(4)));
        let mut flipped = original.clone();
        flipped[20_001] ^= 0x10;
        std::fs::write(&path, &flipped).unwrap();
        let refused = Spill::at(&root, Some((saved, Some(digest))));
        assert!(
            refused.err().is_some_and(|e| e.to_string().contains("do not match")),
            "a flipped byte must be refused"
        );
        std::fs::write(&path, &original).unwrap();
        let mut spill = Spill::at(&root, Some((saved, Some(digest)))).expect("intact");
        assert_eq!(spill.digest().unwrap(), digest);
        let mut buffer = ops(5000, 77);
        spill.flush(&mut buffer).unwrap();
        let whole = std::fs::read(&path).unwrap();
        assert_eq!(spill.digest().unwrap(), *blake3::hash(&whole).as_bytes());
        VERIFY_TEST.with(|n| n.set(None));
        drop(spill);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Option B: the readers of every I/O mode give the ops in order at
    /// every block size, from memory and from a kept mapping.
    #[test]
    fn op_readers_give_the_ops_in_order_in_every_mode() {
        let root = std::env::temp_dir().join(format!("rustred-reader-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let all: Vec<Op> = (0..10_007u32)
            .map(|i| Op::new(OpTag::Add, i % 11, CoefRef(i)))
            .collect();
        let mut spill = Spill::at(&root, None).unwrap();
        let mut buffer = all[..6000].to_vec();
        spill.flush(&mut buffer).unwrap();
        let mut rest = all[6000..].to_vec();
        let mapped = spill.finish(&mut rest).unwrap();
        assert!(matches!(mapped, OpStore::Mapped { .. }));
        assert!(mapped.cache_binding().is_some(), "a kept trace binds a window cache");
        let memory = OpStore::from(all.clone());
        assert!(memory.cache_binding().is_none());
        let same = |a: &Op, b: &Op| a.tag() == b.tag() && a.slot() == b.slot() && a.coefficient() == b.coefficient();
        for store in [&memory, &mapped] {
            for io in [OpsIo::Mmap, OpsIo::DontNeed, OpsIo::Stream] {
                for block in [1usize, 7, 4096, 10_007, 1 << 20] {
                    let mut reader = store.reader(io, block);
                    let mut got = Vec::new();
                    while let Some(ops) = reader.next_block().unwrap() {
                        assert!(ops.len() <= block && !ops.is_empty());
                        got.extend_from_slice(ops);
                        assert_eq!(reader.position(), got.len());
                    }
                    assert_eq!(got.len(), all.len(), "{io:?} {block}");
                    assert!(got.iter().zip(&all).all(|(a, b)| same(a, b)), "{io:?} {block}");
                    assert!(reader.next_block().unwrap().is_none());
                }
            }
        }
        mapped.release_all();
        assert!(mapped.iter().zip(&all).all(|(a, b)| same(a, b)), "released pages read again");
        drop(mapped);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Option B: pages are released only behind the slowest registered
    /// reader, in steps of at least `ADVISE_OPS`; a new reader starts the
    /// mark again at 0; a reader that left no longer holds them back.
    #[test]
    fn pages_are_released_only_behind_the_slowest_reader() {
        let mut readers = Readers::default();
        let a = readers.register();
        let b = readers.register();
        assert_eq!(readers.reached(a, 3 * ADVISE_OPS), None, "b is at 0");
        assert_eq!(readers.reached(b, ADVISE_OPS - 1), None, "below one step");
        assert_eq!(readers.reached(b, ADVISE_OPS), Some((0, ADVISE_OPS)));
        assert_eq!(readers.reached(b, ADVISE_OPS + 5), None);
        readers.leave(b);
        assert_eq!(readers.reached(a, 3 * ADVISE_OPS), Some((ADVISE_OPS, 3 * ADVISE_OPS)));
        let c = readers.register();
        assert_eq!(readers.reached(a, 4 * ADVISE_OPS), None, "c is at 0");
        assert_eq!(readers.reached(c, ADVISE_OPS), Some((0, ADVISE_OPS)));
        readers.leave(a);
        readers.leave(c);
        assert_eq!(readers.reached(a, 9 * ADVISE_OPS), None, "no reader left");
    }

    /// Ops flushed in blocks and finished come back from the mapping in order;
    /// the file is removed with the mapping.
    #[test]
    fn spilled_ops_map_back_in_order_and_leave_no_file() {
        let dir = std::env::temp_dir().join(format!("rustred-spill-test-{}", std::process::id()));
        let mut spill = Spill::create(dir.clone()).unwrap();
        let all: Vec<Op> = (0..1000u32)
            .map(|i| Op::new(OpTag::Add, i % 7, CoefRef(i)))
            .collect();
        let mut buffer = all[..600].to_vec();
        spill.flush(&mut buffer).unwrap();
        assert!(buffer.is_empty());
        let mut rest = all[600..].to_vec();
        let store = spill.finish(&mut rest).unwrap();
        assert!(matches!(store, OpStore::Mapped { .. }));
        assert_eq!(store.len(), all.len());
        for (a, b) in store.iter().zip(&all) {
            assert_eq!(a.tag(), b.tag());
            assert_eq!(a.coefficient(), b.coefficient());
        }
        drop(store);
        assert!(std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0) == 0);
        let _ = std::fs::remove_dir(&dir);
    }

    /// Resume trace binding (correctness fix): a continued state needs its trace file to EXIST, to hold at least the
    /// saved ops and (format v2) to match the saved digest; missing, short by one op, short by a block and one flipped
    /// byte are hard errors (never a created or zero-extended file); an intact or longer file continues, cut back to
    /// the saved ops, with the digest continuing from the verified prefix.
    #[test]
    fn a_resumed_trace_must_exist_hold_the_saved_ops_and_match_its_digest() {
        let root =
            std::env::temp_dir().join(format!("rustred-resume-bind-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ops = |from: u32, n: u32| -> Vec<Op> {
            (from..from + n)
                .map(|i| Op::new(OpTag::Add, i % 5, CoefRef(i)))
                .collect()
        };
        // a fresh run: 3 flushes of 10 ops, digest at the save
        let mut spill = Spill::at(&root, None).unwrap();
        for k in 0..3 {
            let mut buffer = ops(10 * k, 10);
            spill.flush(&mut buffer).unwrap();
        }
        spill.sync().unwrap();
        let (saved, digest) = (spill.flushed as u64, spill.digest().unwrap());
        // ops recorded after the save (lost on resume: cut back)
        let mut buffer = ops(30, 7);
        spill.flush(&mut buffer).unwrap();
        drop(spill);
        let path = root.join("ops.bin");
        let original = std::fs::read(&path).unwrap();
        assert_eq!(original.len() as u64, (saved + 7) * 8);
        let restore = |bytes: Option<&[u8]>| {
            match bytes {
                Some(b) => std::fs::write(&path, b).unwrap(),
                None => {
                    let _ = std::fs::remove_file(&path);
                }
            }
            Spill::at(&root, Some((saved, Some(digest))))
        };
        let refused = |r: Result<Spill, ReductionError>, what: &str| {
            let e = r
                .err()
                .unwrap_or_else(|| panic!("{what}: accepted"))
                .to_string();
            assert!(e.contains("resume refused"), "{what}: {e}");
            e
        };
        let e = refused(restore(None), "missing");
        assert!(e.contains("240 bytes") && e.contains("30 ops"), "{e}");
        assert!(!path.exists(), "a missing trace is never created");
        let e = refused(
            restore(Some(&original[..(saved as usize - 1) * 8])),
            "short by one op",
        );
        assert!(
            e.contains("holds 232 bytes") && e.contains("needs 240 bytes"),
            "{e}"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            232,
            "a short trace is never extended"
        );
        refused(
            restore(Some(&original[..(saved as usize - 10) * 8])),
            "short by a block",
        );
        let mut flipped = original.clone();
        flipped[17] ^= 0x01;
        let e = refused(restore(Some(&flipped)), "one flipped byte");
        assert!(e.contains("do not match"), "{e}");
        // intact (with the 7 ops after the save): continues, cut back to the saved ops, digest continues
        let mut spill = restore(Some(&original)).unwrap();
        assert_eq!(spill.flushed as u64, saved);
        assert_eq!(spill.digest().unwrap(), digest);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), saved * 8);
        let mut buffer = ops(100, 4);
        spill.flush(&mut buffer).unwrap();
        let whole = std::fs::read(&path).unwrap();
        assert_eq!(spill.digest().unwrap(), *blake3::hash(&whole).as_bytes());
        drop(spill);
        // a v1 state (no digest): the length check only
        std::fs::write(&path, &flipped).unwrap();
        assert!(
            Spill::at(&root, Some((saved, None))).is_ok(),
            "v1: length only"
        );
        std::fs::write(&path, &original[..8]).unwrap();
        refused(Spill::at(&root, Some((saved, None))), "v1 short");
        // 12d2 / R-B2: a trace without a saved state (a first state write that never committed) is never truncated
        // by a fresh launch: it is set aside, byte for byte, as ops.bin.orphan-<utc> and the request starts afresh
        std::fs::write(&path, &original).unwrap();
        let spill = Spill::at(&root, None).expect("an orphan trace is set aside");
        assert_eq!(spill.flushed, 0);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0, "a fresh trace");
        drop(spill);
        let orphans: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("ops.bin.orphan-")
            })
            .collect();
        assert_eq!(orphans.len(), 1, "{orphans:?}");
        assert_eq!(
            std::fs::read(&orphans[0]).unwrap(),
            original,
            "the orphan is kept unchanged"
        );
        std::fs::remove_file(&orphans[0]).unwrap();
        std::fs::write(&path, b"").unwrap();
        assert!(
            Spill::at(&root, None).is_ok(),
            "an empty trace file is reused"
        );
        // 12d2: a kept (resume) trace survives its mapping and the replay that reads it
        let mut spill = Spill::at(&root, None).unwrap();
        let mut buffer = ops(0, 9);
        spill.flush(&mut buffer).unwrap();
        assert_eq!(spill.kept_dir().as_deref(), Some(root.as_path()));
        let mut rest = ops(9, 3);
        let store = spill.finish(&mut rest).unwrap();
        assert_eq!(store.len(), 12);
        drop(store);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            12 * 8,
            "kept after the replay's mapping"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
    /// R-B2 (Astra's partial-write witness): a short trace write after a saved prefix is an error naming the file;
    /// the file is cut back to the saved prefix, the spill refuses every later flush, sync and finish (no retried
    /// append can duplicate the partial bytes), the error is a storage stop, and a fresh process resumes from the
    /// saved (count, digest).
    /// The R-B2 tests read the process-wide storage stop: one at a time.
    use super::super::super::resume::STORAGE_STOP_TEST_LOCK as STOP_LOCK;

    #[test]
    fn a_short_trace_write_fails_the_spill_and_keeps_the_saved_prefix() {
        let _serial = STOP_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root =
            std::env::temp_dir().join(format!("rustred-short-write-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ops = |from: u32, n: u32| -> Vec<Op> {
            (from..from + n)
                .map(|i| Op::new(OpTag::Add, i % 5, CoefRef(i)))
                .collect()
        };
        let path = root.join("ops.bin");
        let mut spill = Spill::at(&root, None).unwrap();
        let mut buffer = ops(0, 20);
        spill.flush(&mut buffer).unwrap();
        spill.sync().unwrap();
        let (saved, digest) = (spill.flushed as u64, spill.digest().unwrap());
        // the state that covers the prefix (its content is not read here)
        std::fs::write(root.join("state.bin"), b"state").unwrap();
        let _ = super::super::super::resume::take_storage_stop();
        // a short write: 3 ops and 4 bytes of the next 10 reach the file, then EFBIG
        SHORT_WRITE.with(|c| c.set(Some(28)));
        let mut buffer = ops(20, 10);
        let e = spill.flush(&mut buffer).unwrap_err().to_string();
        assert!(
            e.contains("trace spill write") && e.contains("ops.bin"),
            "{e}"
        );
        assert_eq!(buffer.len(), 10, "the unwritten ops are not dropped");
        assert_eq!(spill.flushed as u64, saved);
        assert_eq!(spill.digest().unwrap(), digest);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            saved * 8,
            "cut back"
        );
        let stop = super::super::super::resume::take_storage_stop().expect("a storage stop");
        assert!(stop.contains("ops.bin"), "{stop}");
        // a retry in this process is refused (the writer never appends again) ...
        let e = spill.flush(&mut buffer).unwrap_err().to_string();
        assert!(e.contains("earlier error"), "{e}");
        assert!(spill.sync().is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), saved * 8);
        let mut rest = Vec::new();
        assert!(spill.finish(&mut rest).is_err());
        // ... and a fresh process continues from the saved prefix
        let mut spill = Spill::at(&root, Some((saved, Some(digest)))).unwrap();
        let mut buffer = ops(20, 10);
        spill.flush(&mut buffer).unwrap();
        let whole = std::fs::read(&path).unwrap();
        assert_eq!(whole.len(), 30 * 8);
        assert_eq!(spill.digest().unwrap(), *blake3::hash(&whole).as_bytes());
        drop(spill);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// R-B2 residual: an orphan trace (no state ever saved) that cannot be set aside (read-only request directory)
    /// is refused, kept unchanged, and the refusal is a storage stop (reduce-files keeps the chunk retryable).
    #[test]
    fn an_orphan_trace_that_cannot_be_set_aside_is_a_storage_stop() {
        use std::os::unix::fs::PermissionsExt;
        let _serial = STOP_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root =
            std::env::temp_dir().join(format!("rustred-orphan-ro-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("ops.bin"), [1u8; 24]).unwrap();
        let _ = super::super::super::resume::take_storage_stop();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o500)).unwrap();
        let result = Spill::at(&root, None);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let stop = super::super::super::resume::take_storage_stop();
        let e = result.err().expect("refused").to_string();
        assert!(
            e.contains("cannot be set aside") && e.contains("no saved state"),
            "{e}"
        );
        assert!(stop.is_some_and(|s| s.contains("ops.bin")));
        assert_eq!(std::fs::read(root.join("ops.bin")).unwrap(), [1u8; 24]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// R-B2 (Astra's persistent-sync witness): a failed trace sync is an error naming the file and a storage stop;
    /// it is never retried, no later flush appends, and a trace no saved state covers is emptied.
    #[test]
    fn a_failed_trace_sync_fails_the_spill() {
        let _serial = STOP_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root =
            std::env::temp_dir().join(format!("rustred-sync-fail-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut spill = Spill::at(&root, None).unwrap();
        let mut buffer: Vec<Op> = (0..8u32)
            .map(|i| Op::new(OpTag::Add, i, CoefRef(i)))
            .collect();
        spill.flush(&mut buffer).unwrap();
        let _ = super::super::super::resume::take_storage_stop();
        FAIL_SYNC.with(|f| f.set(true));
        let e = spill.sync().unwrap_err().to_string();
        assert!(
            e.contains("trace spill sync") && e.contains("ops.bin"),
            "{e}"
        );
        assert!(super::super::super::resume::take_storage_stop().is_some());
        assert!(spill.sync().is_err(), "a failed sync is not retried");
        let mut buffer = vec![Op::new(OpTag::Add, 0, CoefRef(0))];
        assert!(spill.flush(&mut buffer).is_err());
        // no saved state covers the trace: emptied, so a restart starts afresh
        assert_eq!(std::fs::metadata(root.join("ops.bin")).unwrap().len(), 0);
        drop(spill);
        assert!(Spill::at(&root, None).is_ok(), "an empty trace is reused");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// GPFS (coordinator 2026-12-13): resuming a trace that holds exactly the
    /// saved ops opens it read-only (`O_RDONLY` in fdinfo) and never
    /// truncates it (mtime and length unchanged; it also works on a
    /// read-only file), and it maps for the replay; a longer trace is cut and
    /// then kept read-only; an append reopens it for writing and continues
    /// the digest; a trace changed while open read-only, and a read-only file,
    /// refuse the append.
    #[test]
    fn a_resumed_complete_trace_stays_read_only_until_an_append() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;
        let _serial = STOP_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = std::env::temp_dir().join(format!("rustred-ro-resume-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ops = |from: u32, n: u32| -> Vec<Op> {
            (from..from + n)
                .map(|i| Op::new(OpTag::Add, i % 7, CoefRef(i)))
                .collect()
        };
        let access = |spill: &Spill| -> i32 {
            let fd = spill.file.as_ref().unwrap().0.as_raw_fd();
            let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).unwrap();
            let flags = info
                .lines()
                .find_map(|l| l.strip_prefix("flags:"))
                .map(|v| i32::from_str_radix(v.trim(), 8).unwrap())
                .unwrap();
            flags & libc::O_ACCMODE
        };
        let mut spill = Spill::at(&root, None).unwrap();
        let mut buffer = ops(0, 3000);
        spill.flush(&mut buffer).unwrap();
        spill.sync().unwrap();
        assert_eq!(access(&spill), libc::O_WRONLY, "a fresh trace is written");
        let (saved, digest) = (spill.flushed as u64, spill.digest().unwrap());
        drop(spill);
        let path = root.join("ops.bin");
        let original = std::fs::read(&path).unwrap();
        let mtime = || std::fs::metadata(&path).unwrap().modified().unwrap();
        let before = mtime();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // exactly the saved ops: read-only, untouched, mapped for the replay
        let mut spill = Spill::at(&root, Some((saved, Some(digest)))).expect("intact");
        assert_eq!(access(&spill), libc::O_RDONLY);
        spill.sync().unwrap();
        assert_eq!(mtime(), before, "no truncation of a complete trace");
        let store = spill.finish(&mut Vec::new()).unwrap();
        assert!(matches!(store, OpStore::Mapped { .. }));
        assert_eq!(store.len(), 3000);
        for (a, b) in store.iter().zip(&ops(0, 3000)) {
            assert_eq!((a.tag(), a.coefficient()), (b.tag(), b.coefficient()));
        }
        drop(store);
        // a read-only file resumes too, and refuses an append
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let mut spill = Spill::at(&root, Some((saved, Some(digest)))).expect("read-only file");
        let _ = super::super::super::resume::take_storage_stop();
        let e = spill.flush(&mut ops(3000, 5)).unwrap_err().to_string();
        assert!(e.contains("trace reopen for appends"), "{e}");
        assert!(super::super::super::resume::take_storage_stop().is_some());
        drop(spill);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), original);
        // ops recorded after the save are cut, then the trace is read-only
        let mut longer = original.clone();
        longer.extend_from_slice(&[7u8; 64]);
        std::fs::write(&path, &longer).unwrap();
        let mut spill = Spill::at(&root, Some((saved, Some(digest)))).expect("longer");
        assert_eq!(access(&spill), libc::O_RDONLY);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        // an append reopens for writing and continues the digest
        let mut buffer = ops(3000, 41);
        spill.flush(&mut buffer).unwrap();
        spill.sync().unwrap();
        assert_eq!(access(&spill), libc::O_RDWR);
        let whole = std::fs::read(&path).unwrap();
        assert_eq!(whole.len(), original.len() + 41 * std::mem::size_of::<Op>());
        assert_eq!(spill.digest().unwrap(), *blake3::hash(&whole).as_bytes());
        drop(spill);
        // a trace that grows while open read-only refuses the append
        std::fs::write(&path, &original).unwrap();
        let mut spill = Spill::at(&root, Some((saved, Some(digest)))).expect("intact");
        std::fs::write(&path, &longer).unwrap();
        let _ = super::super::super::resume::take_storage_stop();
        let e = spill.flush(&mut ops(3000, 5)).unwrap_err().to_string();
        assert!(e.contains("changed while it was open read-only"), "{e}");
        let _ = super::super::super::resume::take_storage_stop();
        assert_eq!(std::fs::read(&path).unwrap(), longer, "nothing appended");
        drop(spill);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
