//! The recorder's dictionary of distinct coefficients, with an optional
//! spill of large entries to disk (stale-memory work, T277 / T278 14-line
//! records: in their heavy stretches every key interns ~1,400 new, large and
//! rarely re-used coefficients; held in RAM they took the records past
//! 140 GiB).
//!
//! `RUSTRED_DICTIONARY_SPILL_BYTES=<n>` (off by default; needs a spill or
//! resume directory): a new entry whose heap size exceeds `n` bytes is written
//! to `<dir>/dict-<pid>-<seq>.bin` (step-cache codec) and only its 128-bit
//! digest stays in RAM. Small entries stay in RAM (the fast path: most
//! lookups are hits on small, frequent coefficients). Equality against a
//! spilled entry compares digests, computed for the looked-up coefficient only
//! when its 64-bit hash already matches a spilled entry. Reads (end of the
//! record, state saves) stream the spilled entries back. The file is a cache:
//! a resumed request rebuilds it from the saved state, and it is removed when
//! the dictionary is dropped.
//!
//! reg480: the value is read by [`parse_spill_threshold`], which the
//! request-start check (`switches.rs`) shares: `off` or `false` is off (as
//! unset is), a non-negative integer is `n` (`0`: every entry that has heap
//! bytes is spilled), both with surrounding spaces allowed; anything else
//! (e.g. `1G`, `on`, empty) refuses every ordered request at its start,
//! naming the variable (it used to mean off).
//!
//! memlow1 (one exact copy): in a THREADED walk the recorder's entries are
//! the workers' shared-table entries themselves ([`Entries::push_shared`]),
//! which the table holds until the walk ends. memlow2: the table spills
//! their large values itself (`shared_spill.rs`, the same switch); a slot of
//! such an entry reads the value back from the table's file.
use std::borrow::Cow;
use std::cell::Cell;
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::algebra::Coefficient;
use crate::reduction::ReductionError;

use super::super::resume;
use super::super::step_cache::codec::Reader;
use super::{InternEntry, error};

struct Spilled {
    offset: u64,
    len: u32,
    digest: u128,
}

struct DictSpill {
    file: std::fs::File,
    path: PathBuf,
    end: u64,
    threshold: usize,
    template: Coefficient,
    /// Spilled entries by index.
    at: std::collections::HashMap<u32, Spilled>,
}

impl Drop for DictSpill {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// One dictionary entry: in RAM (its own copy, or memlow1: the workers'
/// shared-table entry of the same value, so that a threaded walk holds one
/// exact copy of each coefficient instead of two), or spilled / taken.
/// memlow2: `Owned` is boxed, so that a slot is 16 bytes (a threaded walk
/// stores 8-byte `Shared` handles in it; inline, every slot took the size of
/// a `Coefficient`).
enum Slot {
    Empty,
    Owned(Box<Coefficient>),
    Shared(std::sync::Arc<InternEntry>),
}

#[derive(Default)]
pub(super) struct Entries {
    mem: Vec<Slot>,
    spill: Option<DictSpill>,
    /// memlow2: the encoded values of the workers' shared table, for its
    /// entries' values (`Slot::Shared`).
    shared_values: Option<std::sync::Arc<SharedValues>>,
}

/// The value of `RUSTRED_DICTIONARY_SPILL_BYTES`, for the reader below AND
/// the request-start check (`switches.rs`), so that the two cannot differ:
/// `off` or `false` is `None` (off); a non-negative integer (`usize`) is the
/// threshold in bytes (`0` is NOT off: it spills every entry that has heap
/// bytes); surrounding spaces are allowed; anything else is refused.
pub(crate) fn parse_spill_threshold(text: &str) -> Result<Option<usize>, String> {
    match text.trim() {
        "off" | "false" => Ok(None),
        bytes => bytes.parse::<usize>().map(Some).map_err(|_| {
            format!(
                "RUSTRED_DICTIONARY_SPILL_BYTES={text:?} is not a number of bytes (a non-negative integer, e.g. \
                 1048576; 0 spills every entry with heap bytes), off or false"
            )
        }),
    }
}

/// The threshold of `RUSTRED_DICTIONARY_SPILL_BYTES` (`None`: off). A value
/// [`parse_spill_threshold`] refuses (or one that is not UTF-8) never gets
/// here: `switches::check` refuses it at the request's start.
fn spill_threshold() -> Option<usize> {
    static N: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("RUSTRED_DICTIONARY_SPILL_BYTES")
            .ok()
            .and_then(|text| parse_spill_threshold(&text).ok().flatten())
    })
}

// memlow2: one codec and one digest for both spills (the dictionary's and
// the shared table's), so that their digests compare.
use super::shared_spill::{SharedValues, digest, digest_of, encode};

/// A clone holds every entry in RAM (spilled entries read back): clones are
/// rare (channel replay copies) and must not share the spill file.
impl Clone for Entries {
    fn clone(&self) -> Self {
        Self {
            mem: (0..self.mem.len())
                .map(|i| {
                    Slot::Owned(Box::new(
                        self.get(i)
                            .expect("dictionary spill readable while cloning")
                            .into_owned(),
                    ))
                })
                .collect(),
            spill: None,
            shared_values: None,
        }
    }
}

impl Entries {
    /// Turn the spill on for this dictionary (when the switch is set), with
    /// its file in `dir`; existing entries stay where they are.
    pub(super) fn enable_spill(&mut self, dir: &Path, template: Coefficient) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let Some(threshold) = spill_threshold() else {
            return;
        };
        if self.spill.is_some() {
            return;
        }
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("dict-{}-{seq}.bin", std::process::id()));
        let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
        else {
            eprintln!(
                "rustred: dictionary spill disabled (cannot create {})",
                path.display()
            );
            return;
        };
        self.spill = Some(DictSpill {
            file,
            path,
            end: 0,
            threshold,
            template,
            at: Default::default(),
        });
    }

    /// A RAM-only dictionary of `entries` (channel replay copies).
    pub(super) fn from_vec(entries: Vec<Coefficient>) -> Self {
        Self {
            shared_values: None,
            mem: entries
                .into_iter()
                .map(|coefficient| Slot::Owned(Box::new(coefficient)))
                .collect(),
            spill: None,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.mem.len()
    }

    /// Append a new distinct entry (spilled when large and the spill is on).
    pub(super) fn push(&mut self, coefficient: &Coefficient) -> Result<(), ReductionError> {
        let index = self.mem.len() as u32;
        if let Some(spill) = &mut self.spill
            && super::super::coefficient_heap_bytes(coefficient) > spill.threshold
        {
            let bytes = encode(coefficient);
            let mut file = &spill.file;
            file.write_all(&bytes).map_err(|e| {
                let message = format!("dictionary spill write: {e}");
                super::super::resume::storage_stop(&message);
                error(message)
            })?;
            spill.at.insert(
                index,
                Spilled {
                    offset: spill.end,
                    len: bytes.len() as u32,
                    digest: digest(&bytes),
                },
            );
            spill.end += bytes.len() as u64;
            self.mem.push(Slot::Empty);
            return Ok(());
        }
        self.mem.push(Slot::Owned(Box::new(coefficient.clone())));
        Ok(())
    }

    /// memlow1: append a new distinct entry that is the workers' shared-table
    /// entry itself (no second copy). Never spilled, whatever
    /// `RUSTRED_DICTIONARY_SPILL_BYTES` says: the table holds the entry until
    /// the walk ends, so a spill would only add a file write.
    pub(super) fn push_shared(&mut self, entry: std::sync::Arc<InternEntry>) {
        self.mem.push(Slot::Shared(entry));
    }

    /// Entry `index` (borrowed from RAM or read back from the spill file).
    pub(super) fn get(&self, index: usize) -> Result<Cow<'_, Coefficient>, ReductionError> {
        match self.mem.get(index) {
            Some(Slot::Owned(coefficient)) => return Ok(Cow::Borrowed(&**coefficient)),
            // memlow2: in RAM, or read back from the shared table's spill.
            Some(Slot::Shared(entry)) => return self.read_shared(entry).map(Cow::Owned),
            Some(Slot::Empty) | None => {}
        }
        let spill = self
            .spill
            .as_ref()
            .ok_or_else(|| error("a spilled dictionary entry without its spill"))?;
        let at = spill
            .at
            .get(&(index as u32))
            .ok_or_else(|| error("a dictionary entry is missing"))?;
        // memint1 (batch 5, EN-1; the B2 / D-Nf rule): a failed read of the
        // spill file, or bytes read back that do not match their digest, is a
        // storage stop for batch callers (marked, as the spill's write is; the
        // error itself is unchanged).
        let storage = |detail: String| {
            super::super::resume::storage_stop(&detail);
            error(detail)
        };
        let mut bytes = vec![0u8; at.len as usize];
        spill
            .file
            .read_exact_at(&mut bytes, at.offset)
            .map_err(|e| storage(format!("dictionary spill read: {e}")))?;
        if digest(&bytes) != at.digest {
            return Err(storage(
                "dictionary spill: an entry does not match its digest".to_owned(),
            ));
        }
        let mut r = Reader::new(&bytes);
        resume::get_coefficient(&mut r, &spill.template)
            .map(Cow::Owned)
            .map_err(|e| error(format!("dictionary spill decode: {e}")))
    }

    /// memlow1: entry `index` moved out of the dictionary (its RAM slot is
    /// left empty, so its memory is freed with the returned value) or read
    /// back from the spill file. The dictionary is not looked up afterwards
    /// ([`ModularRecorder::finish`] converts it entry by entry).
    pub(super) fn take(&mut self, index: usize) -> Result<Coefficient, ReductionError> {
        if let Some(slot) = self.mem.get_mut(index) {
            match std::mem::replace(slot, Slot::Empty) {
                Slot::Owned(coefficient) => return Ok(*coefficient),
                // memlow2: decoded from the shared table's encoded value.
                Slot::Shared(entry) => return self.read_shared(&entry),
                Slot::Empty => {}
            }
        }
        self.get(index).map(Cow::into_owned)
    }

    /// Whether entry `index` equals `coefficient`; `cache` holds the digest
    /// of `coefficient` once computed (for a spilled entry only).
    pub(super) fn eq_at(
        &self,
        index: u32,
        coefficient: &Coefficient,
        cache: &Cell<Option<u128>>,
    ) -> bool {
        match self.mem.get(index as usize) {
            Some(Slot::Owned(entry)) => **entry == *coefficient,
            Some(Slot::Shared(entry)) => entry.digest == digest_of(coefficient, cache),
            Some(Slot::Empty) => {
                let Some(at) = self.spill.as_ref().and_then(|s| s.at.get(&index)) else {
                    return false;
                };
                at.digest == digest_of(coefficient, cache)
            }
            None => false,
        }
    }

    /// memlow2: whether entry `index` equals the shared-table entry `entry`
    /// (the recorder interning a worker's entry): the same entry, or the
    /// same digest of the encoded value.
    pub(super) fn eq_entry(&self, index: u32, entry: &std::sync::Arc<InternEntry>) -> bool {
        match self.mem.get(index as usize) {
            Some(Slot::Shared(other)) => std::sync::Arc::ptr_eq(other, entry) || other.digest == entry.digest,
            Some(Slot::Owned(value)) => digest(&encode(value)) == entry.digest,
            Some(Slot::Empty) => self
                .spill
                .as_ref()
                .and_then(|s| s.at.get(&index))
                .is_some_and(|at| at.digest == entry.digest),
            None => false,
        }
    }

    /// memlow2: the shared table's values, for its entries' values.
    pub(super) fn bind_shared(&mut self, values: std::sync::Arc<SharedValues>) {
        self.shared_values = Some(values);
    }

    /// The value of a shared-table entry, decoded.
    fn read_shared(&self, entry: &InternEntry) -> Result<Coefficient, ReductionError> {
        self.shared_values
            .as_ref()
            .ok_or_else(|| error("a shared dictionary entry without the table's values"))?
            .read(&entry.value, entry.digest)
    }

    /// Heap bytes held in RAM, entries spilled, bytes on disk (statistics).
    pub(super) fn census(&self) -> (usize, usize, u64) {
        // Shared entries belong to the workers' table as well: own copies only.
        let heap = self
            .mem
            .iter()
            .filter_map(|slot| match slot {
                Slot::Owned(coefficient) => Some(
                    super::super::coefficient_heap_bytes(coefficient) + std::mem::size_of::<Coefficient>(),
                ),
                Slot::Shared(_) | Slot::Empty => None,
            })
            .sum();
        let (spilled, bytes) = self.spill.as_ref().map_or((0, 0), |s| (s.at.len(), s.end));
        (heap, spilled, bytes)
    }

    pub(super) fn vec_bytes(&self) -> usize {
        self.mem.capacity() * std::mem::size_of::<Slot>()
    }
}

#[cfg(test)]
mod tests {
    /// memint1 (batch 5, EN-1): a spilled entry read back under a wrong
    /// digest (a planted one-byte defect in the spill file) is an error AND a
    /// storage stop, as the spill's write failure is; before the defect the
    /// entry reads back as stored and no stop is set.
    #[test]
    fn a_dictionary_spill_read_failure_is_a_storage_stop() {
        use super::super::super::resume::{STORAGE_STOP_TEST_LOCK, take_storage_stop};
        let _serial = STORAGE_STOP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = take_storage_stop();
        let context = crate::algebra::CoefficientContext::try_new(["d"]).unwrap();
        let value =
            context.coefficient_fixture("(123456789012345678901234567890*d^3-1)/(2*d^2-5*d+3)");
        let dir =
            std::env::temp_dir().join(format!("rustred-dict-spill-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dict.bin");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut entries = super::Entries {
            spill: Some(super::DictSpill {
                file,
                path: path.clone(),
                end: 0,
                threshold: 0,
                template: context.zero(),
                at: Default::default(),
            }),
            ..Default::default()
        };
        entries.push(&value).unwrap();
        assert_eq!(*entries.get(0).unwrap(), value);
        assert_eq!(take_storage_stop(), None);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        assert!(entries.get(0).is_err());
        let stop = take_storage_stop();
        assert!(
            stop.as_deref()
                .is_some_and(|s| s.contains("does not match its digest")),
            "{stop:?}"
        );
        drop(entries);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// memlow2: a dictionary slot is two words (tag + one pointer), whatever
    /// the size of a `Coefficient`; a shared-table entry is 64 bytes (its
    /// value encoded elsewhere, the probe error boxed).
    #[test]
    fn a_slot_is_two_words_and_an_entry_has_no_inline_error() {
        assert_eq!(std::mem::size_of::<super::Slot>(), 16);
        let coefficient = std::mem::size_of::<crate::algebra::Coefficient>();
        assert_eq!(
            std::mem::size_of::<super::InternEntry>(),
            64,
            "InternEntry (Coefficient {coefficient} B)"
        );
    }

    /// reg480: the grammar of `RUSTRED_DICTIONARY_SPILL_BYTES` (shared by the
    /// reader and the request-start check): `0` is a threshold, not off.
    #[test]
    fn the_dictionary_spill_threshold_grammar() {
        use super::parse_spill_threshold as parse;
        assert_eq!(parse("0"), Ok(Some(0)));
        assert_eq!(parse("256"), Ok(Some(256)));
        assert_eq!(parse(" 1024 "), Ok(Some(1024)));
        assert_eq!(parse("\t4096\n"), Ok(Some(4096)));
        assert_eq!(parse("+256"), Ok(Some(256)));
        assert_eq!(parse("007"), Ok(Some(7)));
        assert_eq!(parse(&usize::MAX.to_string()), Ok(Some(usize::MAX)));
        for off in ["off", "false", " off ", "\tfalse\n"] {
            assert_eq!(parse(off), Ok(None), "{off:?}");
        }
        let overflow = format!("{}0", usize::MAX);
        for bad in [
            "",
            " ",
            "1K",
            "1G",
            "-1",
            "on",
            "yes",
            "true",
            "OFF",
            "False",
            "none",
            "0x10",
            "1 024",
            "1_024",
            "1.5",
            "+",
            overflow.as_str(),
        ] {
            let refused = parse(bad).unwrap_err();
            assert!(
                refused.starts_with("RUSTRED_DICTIONARY_SPILL_BYTES="),
                "{bad:?}: {refused}"
            );
        }
    }
}
