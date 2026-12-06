//! memlow2: the values of the workers' shared coefficient table
//! ([`super::SharedIntern`]) in a threaded walk, kept ENCODED.
//!
//! Since the one-copy change of candidate 2 the recorder's dictionary holds
//! the workers' shared-table entries themselves, and the table kept every
//! value as a `Coefficient` (two expanded polynomials, ~25 B per term + 64 B,
//! inside a 200-byte entry) until the walk ended. What the walk reads back
//! of a value is only its equality with a looked-up coefficient; the value
//! itself is read back after the walk (the recorder's `finish`, which builds
//! the replay's dense table), for state saves and for channel copies.
//!
//! So a NEW value is now encoded once, by the worker that met it first and
//! outside the shard lock, in the dictionary's codec (`resume::put_coefficient`,
//! the state files' form: ~65 B per value on the heavy keys), and its entry
//! keeps the 128-bit digest of that encoding: the bytes are written to the
//! table's file `<dir>/shared-dict-<pid>-<seq>.bin` when a trace spill or
//! resume directory exists (`RUSTRED_SHARED_VALUES_SPILL=off` keeps them in
//! RAM), else kept in RAM. Equality is digest equality (as the dictionary
//! spill's: equal coefficients have the same canonical encoding); the digest
//! of a looked-up coefficient is computed at most once per lookup and only
//! when its 64-bit hash matches. A failed write keeps the bytes in RAM (a
//! warning; no value can change). The file is removed with the table.
use std::cell::Cell;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use crate::algebra::Coefficient;
use crate::reduction::ReductionError;

use super::super::resume;
use super::super::step_cache::codec::{Reader, Writer};
use super::error;

/// Bits of a file position's length (`Value::File`): values longer than
/// 16 MiB, or beyond 1 TiB of file, stay in RAM.
const LEN_BITS: u32 = 24;

/// Where an encoded value is: its bytes in RAM, or `offset << 24 | length`
/// in the table's file (16 bytes either way).
pub(super) enum Value {
    Ram(Box<[u8]>),
    File(u64),
}

struct SpillFile {
    file: std::fs::File,
    path: PathBuf,
    /// Bytes reserved so far (writers reserve their range, then write it).
    end: AtomicU64,
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The encoded values of one shared table (their file, the decoding
/// template, statistics).
pub(super) struct SharedValues {
    template: Coefficient,
    spill: OnceLock<SpillFile>,
    warned: AtomicBool,
}

pub(super) fn encode(coefficient: &Coefficient) -> Vec<u8> {
    let mut w = Writer { bytes: Vec::new() };
    resume::put_coefficient(&mut w, coefficient);
    w.bytes
}

pub(super) fn digest(bytes: &[u8]) -> u128 {
    let hash = blake3::hash(bytes);
    u128::from_le_bytes(hash.as_bytes()[..16].try_into().expect("16 bytes"))
}

/// The digest of `coefficient`'s encoding, computed once into `cache`.
pub(super) fn digest_of(coefficient: &Coefficient, cache: &Cell<Option<u128>>) -> u128 {
    cache.get().unwrap_or_else(|| {
        let d = digest(&encode(coefficient));
        cache.set(Some(d));
        d
    })
}

#[cfg(test)]
thread_local! {
    /// Tests: the spill directory of the tables this thread creates (`Some`:
    /// that directory; `None` in the cell: as the environment says).
    pub(crate) static TEST_SPILL: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Tests: values written to every shared table's file in this process.
#[cfg(test)]
pub(crate) static TEST_WRITTEN: AtomicU64 = AtomicU64::new(0);

impl SharedValues {
    /// The values of a new table: written to the trace spill directory when
    /// there is one (tests: [`TEST_SPILL`]), else kept in RAM.
    pub(super) fn for_new_table(template: Coefficient) -> Arc<Self> {
        let values = Arc::new(Self {
            template,
            spill: OnceLock::new(),
            warned: AtomicBool::new(false),
        });
        #[cfg(test)]
        if let Some(dir) = TEST_SPILL.with(|t| t.borrow().clone()) {
            values.spill_to(&dir);
            return values;
        }
        if let Some(dir) = super::spill::spill_dir() {
            values.spill_to(&dir);
        }
        values
    }

    /// Write the values stored from now on to a file in `dir` (once; unless
    /// `RUSTRED_SHARED_VALUES_SPILL=off`). A file that cannot be created
    /// leaves them in RAM.
    pub(super) fn spill_to(&self, dir: &Path) {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        if self.spill.get().is_some()
            || matches!(std::env::var("RUSTRED_SHARED_VALUES_SPILL").as_deref(), Ok("off" | "0" | "false"))
        {
            return;
        }
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("shared-dict-{}-{seq}.bin", std::process::id()));
        match std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(file) => {
                let _ = self.spill.set(SpillFile {
                    file,
                    path,
                    end: AtomicU64::new(0),
                });
            }
            Err(e) => eprintln!(
                "rustred: shared dictionary values stay in memory (cannot create {}: {e})",
                path.display()
            ),
        }
    }

    /// `coefficient` encoded (in the file when there is one) and its digest.
    pub(super) fn store(&self, coefficient: &Coefficient) -> (Value, u128) {
        let bytes = encode(coefficient);
        let d = digest(&bytes);
        if let Some(spill) = self.spill.get()
            && (bytes.len() as u64) < (1 << LEN_BITS)
        {
            let offset = spill.end.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            if offset < 1 << (64 - LEN_BITS) {
                match spill.file.write_all_at(&bytes, offset) {
                    Ok(()) => {
                        #[cfg(test)]
                        TEST_WRITTEN.fetch_add(1, Ordering::Relaxed);
                        return (Value::File(offset << LEN_BITS | bytes.len() as u64), d);
                    }
                    Err(e) => {
                        if !self.warned.swap(true, Ordering::Relaxed) {
                            eprintln!(
                                "rustred: shared dictionary write to {} failed ({e}); values stay in memory",
                                spill.path.display()
                            );
                        }
                    }
                }
            }
        }
        (Value::Ram(bytes.into_boxed_slice()), d)
    }

    /// The value at `value` (decoded; checked against `expected`).
    pub(super) fn read(&self, value: &Value, expected: u128) -> Result<Coefficient, ReductionError> {
        // Review D-Nf (the B2 rule): a failed read of the spill file, or a value read back from it that does not match
        // its digest, is a storage stop for batch callers (marked; the error itself is unchanged).
        let storage = |detail: String| {
            resume::storage_stop(&detail);
            error(detail)
        };
        let file_bytes;
        let bytes: &[u8] = match value {
            Value::Ram(bytes) => bytes,
            Value::File(at) => {
                let spill = self
                    .spill
                    .get()
                    .ok_or_else(|| error("a shared dictionary value without its file"))?;
                let mut buffer = vec![0u8; (at & ((1 << LEN_BITS) - 1)) as usize];
                spill
                    .file
                    .read_exact_at(&mut buffer, at >> LEN_BITS)
                    .map_err(|e| storage(format!("shared dictionary read: {e}")))?;
                file_bytes = buffer;
                &file_bytes
            }
        };
        if digest(bytes) != expected {
            let detail = "shared dictionary: a value does not match its digest".to_owned();
            return Err(match value {
                Value::File(_) => storage(detail),
                Value::Ram(_) => error(detail),
            });
        }
        let mut r = Reader::new(bytes);
        resume::get_coefficient(&mut r, &self.template)
            .map_err(|e| error(format!("shared dictionary decode: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::algebra::CoefficientContext;

    /// Values in RAM and in the file come back as stored (large integers
    /// included); equal values have equal digests, different ones not; a
    /// value under a wrong digest is refused; the file goes with the table.
    #[test]
    fn values_come_back_from_ram_and_file_and_digests_decide_equality() {
        // memint1 (batch 4, review F6): a file value read under a wrong
        // digest marks the process-wide storage stop (8c4987f43, D-Nf): this
        // test holds the lock of the tests that read that stop and clears the
        // stop it sets, so that no other test sees it.
        let _serial = super::super::super::resume::STORAGE_STOP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // memint1 (batch 5, MI-6 / X.L10): a stop another test left behind
        // must not fail the spill=false assertion below
        let _ = super::super::super::resume::take_storage_stop();
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let parse = |text: &str| context.coefficient_fixture(text);
        let values = [
            parse("(3*d-7)/(d-4)"),
            parse("(123456789012345678901234567890*d^3-1)/(2*d^2-5*d+3)"),
            parse("-2/(d-4)"),
        ];
        let dir = std::env::temp_dir().join(format!("rustred-shared-values-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        for spill in [false, true] {
            let table = SharedValues::for_new_table(context.zero());
            if spill {
                table.spill_to(&dir);
            }
            let stored: Vec<(Value, u128)> = values.iter().map(|v| table.store(v)).collect();
            for ((value, d), original) in stored.iter().zip(&values) {
                assert_eq!(matches!(value, Value::File(_)), spill);
                assert_eq!(table.read(value, *d).expect("read"), *original);
                assert_eq!(digest_of(original, &Cell::new(None)), *d);
                assert!(table.read(value, d ^ 1).is_err());
            }
            assert_ne!(stored[0].1, stored[2].1);
            assert_eq!(table.store(&values[1]).1, stored[1].1);
            let stop = super::super::super::resume::take_storage_stop();
            assert_eq!(
                stop.is_some(),
                spill,
                "a wrong digest of a file value is a storage stop: {stop:?}"
            );
        }
        let left: Vec<_> = std::fs::read_dir(&dir).map(|e| e.flatten().collect()).unwrap_or_default();
        assert!(left.is_empty(), "files left: {left:?}");
        let _ = std::fs::remove_dir(&dir);
    }
}
