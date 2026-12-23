//! vk5l-physrun level 2: resumable record pass. With `RUSTRED_RESUME_DIR`
//! (and a modular arithmetic that spills its trace), the scheduler state is
//! saved at phase boundaries (at most every `RUSTRED_RESUME_SECONDS`,
//! default 1800) into `<dir>/<request fingerprint>/state.bin`, beside the
//! spilled ops (`ops.bin`). A later request with the same fingerprint
//! restores it and continues with the next phase; the spilled ops are cut
//! back to the saved count. `RUSTRED_RESUME_STOP_AFTER_PHASE=<n>` stops a
//! request after saving at phase n (tests). The sequential and the pipelined
//! scheduler (several threads) record the same trace and write the same state
//! file (pending keys in compact-form order), so a state saved at one thread
//! count resumes at any other.
//!
//! memlow3 (batch 3): the journaled pass (several threads, see `journal`)
//! walks with a resume directory too: it writes the trace into the request
//! directory and saves the final state once the walk has ended (the same
//! file as the final state of the other schedulers, its pending section
//! empty). A request whose directory holds a final state is continued (as a
//! replay) by the pipelined or sequential scheduler. walk-resume-a (design
//! A): with a save setting ([`JournalCadence`]) the journaled pass also
//! saves inside its phases (at window boundaries) and at phase ends, the
//! same file the other schedulers write, and continues a state saved during
//! the walk by any scheduler; `RUSTRED_RESUME_STOP_FLAG=<file>` makes every
//! scheduler save once and stop when that file exists. The probe seed, when
//! it is not the default, enters the program identity: a state is refused by
//! a run with another seed. A walk stopped without a state starts afresh
//! (its trace is set aside, see `Spill::at`).
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::OrderedKernel;
use crate::algebra::{Coefficient, PlainText};

#[cfg(test)]
thread_local! {
    /// Tests: the resume root of the requests run on this thread (replaces
    /// `RUSTRED_RESUME_DIR`, which is read by every test of the process).
    pub(crate) static TEST_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) const RESUME_VERSION: &str = "rustred.resume-state.v1";
/// The leading bytes of a state file written since the trace digest (format
/// v2: a BLAKE3 digest of the trace prefix follows the op count). The request
/// fingerprint keeps using [`RESUME_VERSION`], so states of both formats are
/// found in the same request directory; v1 states are read with a length
/// check of the trace only (a warning says so).
/// 12d2 state format: magic, phase, recorder section (op count, trace
/// digest, ...), scheduler sections, BLAKE3 of the program identity, and last
/// the BLAKE3 of every preceding byte of the file (the state's own digest).
pub(crate) const STATE_FORMAT: &str = "rustred.resume-state.v3";
/// walk1 (batch-5 WK-9): the same format, written when the trace holds slots
/// at or above 2^SLOT_BITS (2^29: the W1 slot field's high bits): a binary from before W1
/// refuses such a state by its magic instead of misreading those ops. Read
/// as [`STATE_FORMAT`]. Same length.
pub(crate) const STATE_FORMAT_WIDE: &str = "rustred.resume-state.v4";

pub(crate) fn dir() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(dir) = TEST_DIR.with(|dir| dir.borrow().clone()) {
        return Some(dir);
    }
    std::env::var_os("RUSTRED_RESUME_DIR").map(PathBuf::from)
}

pub(crate) fn interval() -> f64 {
    std::env::var("RUSTRED_RESUME_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1800.0)
}

static CALLER_COMMIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PENDING_COMMIT: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn set_caller_commit(on: bool) {
    CALLER_COMMIT.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn caller_commit() -> bool {
    match std::env::var("RUSTRED_RESUME_COMMIT").as_deref() {
        Ok("caller") => true,
        Ok("engine") => false,
        _ => CALLER_COMMIT.load(std::sync::atomic::Ordering::Relaxed),
    }
}

fn remove_request(dir: &Path) {
    let _ = std::fs::remove_file(dir.join("state.bin"));
    let _ = std::fs::remove_file(dir.join("ops.bin"));
    // the resumable sampled replay's point store of this request
    let _ = std::fs::remove_file(dir.join("samples.jsonl"));
    // replay-io-simd-u32 (Option D): the window cache of its trace
    let _ = std::fs::remove_file(dir.join(super::modular::WINDOW_CACHE_FILE));
    // walk-resume-a (gate point P): a trace set aside by an earlier launch
    // that never saved a state (`ops.bin.orphan-<utc>`): nothing continues
    // from it, and the request's result now exists.
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("ops.bin.orphan-"))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// The result of the request in `dir` exists: remove its state and trace, or
/// keep them for [`commit`] (caller-commit mode).
pub(crate) fn result_ready(dir: PathBuf) {
    if caller_commit() {
        eprintln!(
            "rustred resume: result ready; state and trace in {} kept until the caller commits its output",
            dir.display()
        );
        PENDING_COMMIT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(dir);
    } else {
        remove_request(&dir);
    }
}

pub(crate) fn commit() -> usize {
    let pending = std::mem::take(
        &mut *PENDING_COMMIT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    for dir in &pending {
        remove_request(dir);
    }
    pending.len()
}

/// A save inside a phase is due: every `RUSTRED_RESUME_INPHASE_SECONDS`
/// (default: the phase-end interval, `RUSTRED_RESUME_SECONDS`), checked every
/// 4096 keys; `RUSTRED_RESUME_INPHASE_KEYS=<n>` (tests): every n keys instead.
/// `RUSTRED_RESUME_INPHASE=0` disables saves inside phases.
pub(crate) fn inphase_due(keys: usize, last_save: &std::time::Instant) -> bool {
    use std::sync::OnceLock;
    #[cfg(test)]
    if let Some(every) = TEST_INPHASE_KEYS.with(std::cell::Cell::get) {
        return every > 0 && keys.is_multiple_of(every);
    }
    static ON: OnceLock<bool> = OnceLock::new();
    static KEYS: OnceLock<Option<usize>> = OnceLock::new();
    static SECONDS: OnceLock<f64> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("RUSTRED_RESUME_INPHASE").as_deref() != Ok("0")) {
        return false;
    }
    if let Some(every) = *KEYS.get_or_init(|| {
        std::env::var("RUSTRED_RESUME_INPHASE_KEYS")
            .ok()
            .and_then(|v| v.parse().ok())
    }) {
        return every > 0 && keys.is_multiple_of(every);
    }
    keys.is_multiple_of(4096)
        && last_save.elapsed().as_secs_f64()
            >= *SECONDS.get_or_init(|| {
                std::env::var("RUSTRED_RESUME_INPHASE_SECONDS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_else(interval)
            })
}

/// The resume directory's filesystem has less than `RUSTRED_RESUME_DISK_MIN_GB`
/// (default 50) GB available, or the host's disk guard raised
/// `RUSTRED_DISK_LOW_FLAG` (a file path; set by the lane's environment).
pub(crate) fn disk_low(dir: &Path) -> bool {
    use std::sync::OnceLock;
    static MIN: OnceLock<u64> = OnceLock::new();
    let min_gb = *MIN.get_or_init(|| {
        std::env::var("RUSTRED_RESUME_DISK_MIN_GB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(50)
    });
    if std::env::var_os("RUSTRED_DISK_LOW_FLAG").is_some_and(|flag| Path::new(&flag).exists()) {
        return true;
    }
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: statvfs on a NUL-terminated path into a zeroed struct.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    let available = stat.f_bavail as u64 * stat.f_frsize as u64;
    available < min_gb.saturating_mul(1 << 30)
}

/// Test hook: stop right after the first save inside a phase.
pub(crate) fn stop_inphase() -> bool {
    #[cfg(test)]
    if TEST_INPHASE_KEYS.with(std::cell::Cell::get).is_some() {
        return TEST_STOP_INPHASE.with(std::cell::Cell::get);
    }
    std::env::var("RUSTRED_RESUME_STOP_INPHASE").as_deref() == Ok("1")
}

#[cfg(test)]
thread_local! {
    /// walk-resume-a tests: the sequential walk on this thread saves inside
    /// its phases every n keys (`RUSTRED_RESUME_INPHASE_KEYS`) and, with
    /// [`TEST_STOP_INPHASE`], stops after its first such save
    /// (`RUSTRED_RESUME_STOP_INPHASE=1`); `None`: the environment.
    pub(crate) static TEST_INPHASE_KEYS: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static TEST_STOP_INPHASE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

pub(crate) fn stop_after_phase() -> Option<usize> {
    std::env::var("RUSTRED_RESUME_STOP_AFTER_PHASE")
        .ok()
        .and_then(|v| v.parse().ok())
}

/// walk-resume-a: `RUSTRED_RESUME_STOP_FLAG=<file>`: once the file exists,
/// the walk saves its state at its next save point and stops (a storage
/// stop: restart to continue), as a low disk does, without reusing the
/// low-disk flag. Save points: the sequential walk every 4,096 keys inside a
/// phase and at every phase end; the journaled walk at its next window
/// boundary; the pipelined walk at its next phase end. Inside a phase where
/// no state can be written (phase 0, or a phase the kernel refuses) the flag
/// waits for the end of that phase (said once on stderr), where the walk
/// saves its state and stops; in the last phase the walk ends with its final
/// state. A save that is refused is said on stderr and the stop says that no
/// state was written (the last state, if any, stays). Where the flag cannot
/// act (a walk without a resume directory, a channel request, the replay
/// after the walk) one stderr line says so ([`stop_flag_inert`]).
pub(crate) fn stop_flag() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(flag) = TEST_STOP_FLAG.with(|flag| flag.borrow().clone()) {
        return Some(flag);
    }
    std::env::var_os("RUSTRED_RESUME_STOP_FLAG").map(PathBuf::from)
}

#[cfg(test)]
thread_local! {
    /// Tests: the stop flag of the requests run on this thread (replaces
    /// `RUSTRED_RESUME_STOP_FLAG`).
    pub(crate) static TEST_STOP_FLAG: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// walk-resume-a: the stop flag of [`stop_flag`] exists (one `stat`).
pub(crate) fn stop_flag_raised() -> Option<PathBuf> {
    stop_flag().filter(|flag| flag.exists())
}

/// walk-resume-a (gate point 10): with a stop flag set, one stderr line
/// (once per process and `what`) that it cannot stop `what`, which runs to
/// its end.
pub(crate) fn stop_flag_inert(what: &str) {
    let Some(flag) = stop_flag() else {
        return;
    };
    static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if said.iter().any(|said| said == what) {
        return;
    }
    said.push(what.to_owned());
    eprintln!(
        "rustred resume: the stop flag {} cannot stop {what}: it is not read there, and the run goes on to its end",
        flag.display()
    );
}

/// walk-resume-a: the last completed phase recorded in the state file at
/// `path` (its magic, then that phase), read from its first bytes only;
/// `None` when the file is missing, short or of another format (the
/// scheduler that restores it then reports why).
pub(crate) fn saved_phase(path: &Path) -> Option<usize> {
    use std::io::Read;
    let mut head = [0u8; 48];
    let mut file = std::fs::File::open(path).ok()?;
    let mut filled = 0;
    while filled < head.len() {
        match file.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    let magic = STATE_FORMAT.len();
    let known = [STATE_FORMAT, STATE_FORMAT_WIDE, RESUME_VERSION];
    if filled <= magic || !known.iter().any(|m| head.starts_with(m.as_bytes())) {
        return None;
    }
    let mut r = super::step_cache::codec::Reader::new(&head[magic..filled]);
    usize::try_from(r.varint().ok()?).ok()
}

/// walk-resume-a: when the journaled walk saves its state while it runs.
/// Without any of these settings it saves none (only its final state, as
/// before): nothing changes unless one is set.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct JournalCadence {
    /// Seconds between saves inside a phase (at a window boundary):
    /// `RUSTRED_RESUME_INPHASE_SECONDS`, else `RUSTRED_RESUME_SECONDS`;
    /// `None` with `RUSTRED_RESUME_INPHASE=0` or neither set.
    pub(crate) inphase_seconds: Option<f64>,
    /// `RUSTRED_RESUME_INPHASE_KEYS=<n>` (tests): a save inside a phase at
    /// the first window boundary after every n-th processed key.
    pub(crate) inphase_keys: Option<usize>,
    /// Seconds between saves at phase ends: `RUSTRED_RESUME_SECONDS`, else
    /// the in-phase interval.
    pub(crate) phase_end_seconds: Option<f64>,
    /// `RUSTRED_RESUME_STOP_AFTER_PHASE=<n>` (tests): save after phase n and stop.
    pub(crate) stop_after_phase: Option<usize>,
    /// `RUSTRED_RESUME_STOP_INPHASE=1` (tests): stop after the first save
    /// inside a phase.
    pub(crate) stop_inphase: bool,
    /// [`stop_flag`].
    pub(crate) stop_flag: Option<PathBuf>,
}

impl JournalCadence {
    /// From the settings `var` reads (the environment); `None` when none
    /// asks for a save.
    pub(crate) fn from_settings(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let seconds = |name: &str| {
            var(name)
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|s| s.is_finite() && *s >= 0.0)
        };
        let phase_end = seconds("RUSTRED_RESUME_SECONDS");
        let inphase_on = var("RUSTRED_RESUME_INPHASE").as_deref() != Some("0");
        let inphase = seconds("RUSTRED_RESUME_INPHASE_SECONDS").or(phase_end);
        let cadence = Self {
            inphase_seconds: inphase.filter(|_| inphase_on),
            inphase_keys: var("RUSTRED_RESUME_INPHASE_KEYS")
                .and_then(|v| v.trim().parse::<usize>().ok())
                .filter(|&n| n > 0 && inphase_on),
            phase_end_seconds: phase_end.or(inphase),
            stop_after_phase: var("RUSTRED_RESUME_STOP_AFTER_PHASE")
                .and_then(|v| v.trim().parse().ok()),
            stop_inphase: var("RUSTRED_RESUME_STOP_INPHASE").as_deref() == Some("1"),
            stop_flag: var("RUSTRED_RESUME_STOP_FLAG").map(PathBuf::from),
        };
        (cadence != Self::default()).then_some(cadence)
    }

    /// From the environment (tests: [`TEST_CADENCE`] on this thread).
    pub(crate) fn environment() -> Option<Self> {
        #[cfg(test)]
        if let Some(test) = TEST_CADENCE.with(|cadence| cadence.borrow().clone()) {
            return test;
        }
        Self::from_settings(|name| std::env::var(name).ok())
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: the journaled walk's cadence on this thread (`Some(None)`: no
    /// saves; `None`: the environment).
    pub(crate) static TEST_CADENCE: std::cell::RefCell<Option<Option<JournalCadence>>> =
        const { std::cell::RefCell::new(None) };
}

/// Write a coefficient (numerator, denominator) with the step-cache codec.
pub(crate) fn put_coefficient(w: &mut super::step_cache::codec::Writer, c: &Coefficient) {
    w.polynomial(&c.numerator);
    w.polynomial(&c.denominator);
}

pub(crate) fn get_coefficient(
    r: &mut super::step_cache::codec::Reader<'_>,
    template: &Coefficient,
) -> Result<Coefficient, String> {
    let numerator = r.polynomial(&template.numerator)?;
    let denominator = r.polynomial(&template.denominator)?;
    Ok(Coefficient {
        numerator,
        denominator,
    })
}

/// The directory of one request: blake3 of the version, the encoded input
/// keys with their coefficients and the conditions. `None` when a key has
/// no compact encoding (the request is then not resumable).
pub(crate) fn request_dir<K: OrderedKernel>(
    root: &Path,
    initial: &BTreeMap<K::Key, Coefficient>,
    conditions: &[Coefficient],
    selection: &[u8],
) -> Option<PathBuf> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(RESUME_VERSION.as_bytes());
    let mut bytes = Vec::new();
    for (key, value) in initial {
        bytes.clear();
        if !K::tail_encode(key, &mut bytes) {
            return None;
        }
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
        hasher.update(value.plain_text().as_bytes());
    }
    for c in conditions {
        hasher.update(c.plain_text().as_bytes());
    }
    // 12d2: a target selection (empty for a full run: the directory of a full
    // run is unchanged, so earlier full-run states stay reachable).
    if !selection.is_empty() {
        hasher.update(b"rustred.resume-selection");
        hasher.update(&(selection.len() as u64).to_le_bytes());
        hasher.update(selection);
    }
    // walk1 (batch-3 review W-N5): a CLI built with the test-only feature
    // `slot-split-test` writes op words split at 18 bits; its states go to a
    // directory of their own, so that a production binary (29 bits) never
    // finds them and such a build never finds a production state. The
    // directory of a production build (and of unit tests) is unchanged.
    #[cfg(all(not(test), feature = "slot-split-test"))]
    {
        hasher.update(b"rustred.resume-slot-split");
        hasher.update(&super::modular::SLOT_SPLIT_BITS.to_le_bytes());
    }
    Some(root.join(hasher.finalize().to_hex().to_string()))
}

/// eng-mem: the staged bytes of a [`StateWriter`] are moved to the file
/// once they reach this size.
const STATE_DRAIN: usize = 1 << 20;

/// eng-mem: a state file written as it is produced (no whole-state buffer):
/// the codec primitives write into a small staging [`Writer`] (`Deref`),
/// which [`Self::drain`] moves into the file and into the BLAKE3 of the
/// file's bytes (the state's own digest, appended by [`write_state`]). The
/// first I/O error is kept and returned by [`write_state`]; later bytes
/// are dropped.
pub(crate) struct StateWriter {
    staged: super::step_cache::codec::Writer,
    file: std::fs::File,
    hasher: blake3::Hasher,
    written: u64,
    error: Option<std::io::Error>,
}

impl StateWriter {
    fn new(file: std::fs::File) -> Self {
        Self {
            staged: super::step_cache::codec::Writer {
                bytes: Vec::with_capacity(STATE_DRAIN + (STATE_DRAIN >> 2)),
            },
            file,
            hasher: blake3::Hasher::new(),
            written: 0,
            error: None,
        }
    }

    /// Move the staged bytes to the file when they reach [`STATE_DRAIN`].
    #[inline]
    pub(crate) fn drain(&mut self) {
        if self.staged.bytes.len() >= STATE_DRAIN {
            self.flush_staged();
        }
    }

    fn flush_staged(&mut self) {
        use std::io::Write;
        let bytes = &self.staged.bytes;
        self.hasher.update(bytes);
        if self.error.is_none()
            && let Err(error) = self.file.write_all(bytes)
        {
            self.error = Some(error);
        }
        self.written += bytes.len() as u64;
        self.staged.bytes.clear();
    }

    /// The state's own digest appended (BLAKE3 of every byte before it),
    /// everything written and the file synced: its size.
    fn finish(mut self) -> std::io::Result<u64> {
        self.flush_staged();
        let own = self.hasher.finalize();
        self.staged.bytes.extend_from_slice(own.as_bytes());
        self.flush_staged();
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        self.file.sync_all()?;
        Ok(self.written)
    }
}

impl std::ops::Deref for StateWriter {
    type Target = super::step_cache::codec::Writer;
    fn deref(&self) -> &Self::Target {
        &self.staged
    }
}

impl std::ops::DerefMut for StateWriter {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.staged
    }
}

/// eng-mem: why a streamed state was not written.
pub(crate) enum StateFailure<E> {
    /// The content could not be produced (`body`'s hard error).
    Content(E),
    /// Creating, writing, syncing or publishing the file failed.
    Write(std::io::Error),
}

/// eng-mem: the state that `body` writes, durably at `path` (R-B2), as a
/// whole-state buffer was before (`write_atomic`): streamed into
/// `<path>.tmp` with the state's own digest last, fsynced, renamed over
/// `path`, and the directory fsynced. On any failure, and when `body`
/// declines (`Ok(Err(reason))`: no state), the temporary file is removed and
/// the previous `path` is untouched, so a partial write is never published.
/// Returns the size of the published state.
pub(crate) fn write_state<E>(
    path: &Path,
    body: impl FnOnce(&mut StateWriter) -> Result<Result<(), String>, E>,
) -> Result<Result<u64, String>, StateFailure<E>> {
    let tmp = path.with_extension("tmp");
    let file = std::fs::File::create(&tmp).map_err(StateFailure::Write)?;
    let mut w = StateWriter::new(file);
    let produced = body(&mut w);
    let written = match produced {
        Ok(Ok(())) => w.finish(),
        Ok(Err(reason)) => {
            drop(w);
            let _ = std::fs::remove_file(&tmp);
            return Ok(Err(reason));
        }
        Err(error) => {
            drop(w);
            let _ = std::fs::remove_file(&tmp);
            return Err(StateFailure::Content(error));
        }
    };
    let publish = written.and_then(|size| {
        std::fs::rename(&tmp, path)?;
        if let Some(parent) = path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        Ok(size)
    });
    match publish {
        Ok(size) => Ok(Ok(size)),
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(StateFailure::Write(error))
        }
    }
}

/// eng-mem: the window a [`StateReader`] refills at least (and keeps
/// filled ahead of every item).
const STATE_WINDOW: usize = 8 << 20;

/// eng-mem: a saved state read as it is parsed (no whole-file buffer): a
/// window of the file's first `body` bytes, refilled and grown as items
/// need it. [`Self::item`] parses one item with the codec [`Reader`]
/// (counts bounded by the whole body, as a reader over the whole file);
/// an item that runs past the window is parsed again from its start once
/// the window holds more of the file, so `f` must have no effect when it
/// fails.
///
/// [`Reader`]: super::step_cache::codec::Reader
pub(crate) struct StateReader {
    source: Box<dyn std::io::Read>,
    window: Vec<u8>,
    /// Consumed bytes of `window`.
    at: usize,
    /// Bytes of the body not read into `window` yet.
    left: u64,
    body: usize,
    /// The least refill ([`STATE_WINDOW`]; smaller in tests).
    chunk: usize,
}

impl StateReader {
    /// The first `body` bytes of `source`.
    pub(crate) fn new(source: impl std::io::Read + 'static, body: u64) -> Self {
        Self::with_chunk(source, body, STATE_WINDOW)
    }

    fn with_chunk(source: impl std::io::Read + 'static, body: u64, chunk: usize) -> Self {
        Self {
            source: Box::new(source),
            window: Vec::new(),
            at: 0,
            left: body,
            body: usize::try_from(body).unwrap_or(usize::MAX),
            chunk: chunk.max(1),
        }
    }

    /// Read more of the body: at least `more` bytes beyond the unconsumed
    /// ones (all that is left if less).
    fn fill(&mut self, more: usize) -> Result<(), String> {
        use std::io::Read;
        self.window.drain(..self.at);
        self.at = 0;
        let want = (more.max(self.chunk) as u64).min(self.left) as usize;
        let start = self.window.len();
        self.window.resize(start + want, 0);
        self.source
            .read_exact(&mut self.window[start..])
            .map_err(|e| format!("state read: {e}"))?;
        self.left -= want as u64;
        Ok(())
    }

    fn parse<T>(
        &mut self,
        advance: bool,
        mut f: impl FnMut(&mut super::step_cache::codec::Reader<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.left > 0 && self.window.len() - self.at < self.chunk / 2 {
            self.fill(self.chunk)?;
        }
        loop {
            let unread = &self.window[self.at..];
            let mut r = super::step_cache::codec::Reader::window(unread, self.body);
            match f(&mut r) {
                Ok(value) => {
                    if advance {
                        self.at += unread.len() - r.remaining();
                    }
                    return Ok(value);
                }
                Err(_) if r.short() && self.left > 0 => {
                    let more = 2 * unread.len();
                    self.fill(more)?;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Parse and consume one item.
    pub(crate) fn item<T>(
        &mut self,
        f: impl FnMut(&mut super::step_cache::codec::Reader<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        self.parse(true, f)
    }

    /// Parse the next item without consuming it.
    pub(crate) fn peek<T>(
        &mut self,
        f: impl FnMut(&mut super::step_cache::codec::Reader<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        self.parse(false, f)
    }
}

static STORAGE_STOP: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// R-B2: a request stopped for a storage reason (a low-disk pause, a failed
/// checkpoint or trace / dictionary spill write or sync, a refused resume, a
/// test stop): its error is not a result. Recorded (first message kept) for
/// batch callers ([`take_storage_stop`]), which must leave the request
/// retryable instead of recording the error as its output.
pub(crate) fn storage_stop(message: &str) {
    let mut stop = STORAGE_STOP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if stop.is_none() {
        *stop = Some(message.to_owned());
    }
}

/// Tests that raise or read the process-wide storage stop: one at a time.
#[cfg(test)]
pub(crate) static STORAGE_STOP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Tests: the caller-commit mode and the pending list are process-wide, so the
/// tests that switch it on and commit run one at a time (batch 6).
#[cfg(test)]
pub(crate) static CALLER_COMMIT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// R-B2: the storage stop recorded since the last call, cleared.
pub(crate) fn take_storage_stop() -> Option<String> {
    STORAGE_STOP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::algebra::CoefficientContext;
    use crate::reduction::ordered_reduction::step_cache::codec::{Reader, Writer};

    /// walk-resume-a (gate point P): removing a request whose result exists
    /// removes a set-aside trace (`ops.bin.orphan-<utc>`) and then the
    /// directory; another file keeps the directory.
    #[test]
    fn a_finished_request_drops_its_set_aside_traces() {
        let root = std::env::temp_dir().join(format!(
            "rustred-walk-resume-a-orphans-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for name in [
            "state.bin",
            "ops.bin",
            "samples.jsonl",
            "ops.bin.orphan-20261210T000000Z",
            "ops.bin.orphan-20261210T000001Z",
        ] {
            std::fs::write(root.join(name), b"x").unwrap();
        }
        remove_request(&root);
        assert!(!root.exists(), "the directory is removed with its set-aside traces");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("ops.bin.orphan-20261210T000000Z"), b"x").unwrap();
        std::fs::write(root.join("notes.txt"), b"x").unwrap();
        remove_request(&root);
        assert!(root.join("notes.txt").exists() && !root.join("ops.bin.orphan-20261210T000000Z").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A coefficient of the resume state comes back equal.
    #[test]
    fn resume_coefficients_round_trip() {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let d = context.parameter("d").unwrap();
        let limits = crate::algebra::ExactAlgebraLimits::default();
        let value = context
            .try_div(
                &context.try_add(&d, &context.integer(3), limits).unwrap(),
                &context.try_mul(&d, &d, limits).unwrap(),
                limits,
            )
            .unwrap();
        let mut w = Writer { bytes: Vec::new() };
        put_coefficient(&mut w, &value);
        put_coefficient(&mut w, &context.integer(-7));
        let mut r = Reader::new(&w.bytes);
        let template = context.zero();
        assert_eq!(get_coefficient(&mut r, &template).unwrap(), value);
        assert_eq!(
            get_coefficient(&mut r, &template).unwrap(),
            context.integer(-7)
        );
        assert!(r.is_empty());
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rustred-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// eng-mem: a streamed state is published only whole: its bytes are
    /// what the body wrote followed by their BLAKE3; a body that declines or
    /// fails leaves the previous state untouched and no temporary file.
    #[test]
    fn a_streamed_state_is_published_whole_or_not_at_all() {
        let dir = scratch_dir("state-writer-test");
        let path = dir.join("state.bin");
        let size = write_state::<()>(&path, |w| {
            for i in 0..(3 * STATE_DRAIN as u64 / 2) {
                w.varint(i);
                w.drain();
            }
            Ok(Ok(()))
        });
        let file = std::fs::read(&path).unwrap();
        assert!(matches!(size, Ok(Ok(n)) if n == file.len() as u64));
        let mut reference = Writer::default();
        for i in 0..(3 * STATE_DRAIN as u64 / 2) {
            reference.varint(i);
        }
        let body = file.len() - 32;
        assert_eq!(file[..body], reference.bytes[..]);
        assert_eq!(file[body..], *blake3::hash(&reference.bytes).as_bytes());
        assert!(!dir.join("state.tmp").exists());
        let declined = write_state::<()>(&path, |w| {
            w.raw(b"half a state");
            Ok(Err("no compact form".to_owned()))
        });
        assert!(matches!(declined, Ok(Err(reason)) if reason == "no compact form"));
        let failed = write_state::<&str>(&path, |w| {
            w.raw(&[7; 3 * STATE_DRAIN]);
            w.drain();
            Err("trace sync")
        });
        assert!(matches!(failed, Err(StateFailure::Content("trace sync"))));
        assert_eq!(std::fs::read(&path).unwrap(), file);
        assert!(!dir.join("state.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// eng-mem: items read through a small window come back as written,
    /// also items longer than the window and large integers whose length
    /// exceeds the window (counts are bounded by the whole body); a peek
    /// does not consume; past the body an item fails.
    #[test]
    fn a_state_reader_parses_items_across_its_window() {
        use symbolica::domains::integer::Integer;
        let big = Integer::from(u128::MAX) * Integer::from(u128::MAX) * Integer::from(u128::MAX);
        let mut w = Writer::default();
        let blob = |i: usize| -> Vec<u8> { (0..(i * 7) % 61).map(|j| (i + j) as u8).collect() };
        for i in 0..400usize {
            w.varint(i as u64);
            w.len(blob(i).len());
            w.raw(&blob(i));
            if i % 50 == 0 {
                w.integer(&big);
            }
        }
        let bytes = w.bytes.clone();
        for chunk in [1, 5, 16, 1 << 20] {
            let mut r = StateReader::with_chunk(
                std::io::Cursor::new(bytes.clone()),
                bytes.len() as u64,
                chunk,
            );
            for i in 0..400usize {
                assert_eq!(r.peek(|r| r.varint()).unwrap(), i as u64);
                let (n, b) = r
                    .item(|r| {
                        let n = r.varint()?;
                        let len = r.len(usize::MAX)?;
                        Ok((n, r.take(len)?.to_vec()))
                    })
                    .unwrap();
                assert_eq!((n, b), (i as u64, blob(i)));
                if i % 50 == 0 {
                    assert_eq!(r.item(|r| r.integer()).unwrap(), big);
                }
            }
            assert!(r.item(|r| r.u8()).is_err());
        }
    }
}
