//! Framing-only index and on-demand use of the existing native atom decoder.
//! Trusted generated input only, exactly like DecodedCoefficientTable.

use super::bytes::{ByteCursor, SharedCoefficientBytes};
use super::error::check_limit;
use super::native::{preflight_native_frame_header, preflight_state_export};
use super::{BinaryIoError, BinaryIoLimits, CoefficientId};
use crate::algebra::Coefficient;
use std::{
    collections::BTreeMap,
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex},
};
use symbolica::state::{State, StateMap};

enum FactoredAccess {
    Eager(Vec<Coefficient>),
    OnDemand(super::factored::OnDemandFactoredSection),
}

impl FactoredAccess {
    fn len(&self) -> usize {
        match self {
            Self::Eager(coefficients) => coefficients.len(),
            Self::OnDemand(section) => section.len(),
        }
    }

    fn get(&self, index: usize) -> Result<Coefficient, BinaryIoError> {
        match self {
            Self::Eager(coefficients) => coefficients
                .get(index)
                .cloned()
                .ok_or(BinaryIoError::Invalid("coefficient ID is outside table")),
            Self::OnDemand(section) => section.expand(index),
        }
    }
}

fn factored_eager() -> bool {
    std::env::var("RUSTRED_COEF_FORM_EAGER").is_ok_and(|v| v == "1")
}

struct Imported {
    state: Option<Arc<StateMap>>,
    coefficients: BTreeMap<usize, Arc<Coefficient>>,
}

/// Owns encoded bytes and a bounded frame index, not eagerly decoded algebra.
/// State import occurs once on first selected access; only accessed coefficients
/// are cached. IDs remain local to this exact table.
pub struct LazyDecodedCoefficientTable {
    state: SharedCoefficientBytes,
    atoms: SharedCoefficientBytes,
    frames: Vec<Range<usize>>,
    limits: BinaryIoLimits,
    imported: Mutex<Imported>,
    /// coef-form: a factored / shared section (`factored::is_factored_table`)
    /// is read ON DEMAND (batch 12): offsets at construction, a dictionary
    /// entry decoded on first need, a coefficient multiplied back on access
    /// (`RUSTRED_COEF_FORM_EAGER=1`: the whole section decoded at
    /// construction, the behaviour before batch 12).
    factored: Option<FactoredAccess>,
    /// t162-export: keep decoded coefficients (default). Without retention
    /// every access decodes its frame again and nothing is cached: a consumer
    /// that reads each coefficient once and keeps its own (interned) copy
    /// never holds the decoded table.
    retain: bool,
}

impl LazyDecodedCoefficientTable {
    pub fn new(
        state: Arc<[u8]>,
        atoms: Arc<[u8]>,
        limits: BinaryIoLimits,
    ) -> Result<Self, BinaryIoError> {
        Self::from_shared(
            SharedCoefficientBytes::from_arc(state),
            SharedCoefficientBytes::from_arc(atoms),
            limits,
        )
    }

    pub(crate) fn from_shared(
        state: SharedCoefficientBytes,
        atoms: SharedCoefficientBytes,
        limits: BinaryIoLimits,
    ) -> Result<Self, BinaryIoError> {
        check_limit("Symbolica state bytes", state.len(), limits.max_state_bytes)?;
        check_limit(
            "coefficient table bytes",
            atoms.len(),
            limits.max_total_atom_bytes,
        )?;
        check_limit(
            "coefficient program bytes",
            state
                .len()
                .checked_add(atoms.len())
                .ok_or(BinaryIoError::Invalid("coefficient byte count overflow"))?,
            limits.max_program_bytes,
        )?;
        let head = atoms
            .slice(0..atoms.len().min(8))?
            .read()?
            .as_ref()
            .to_vec();
        if super::factored::is_factored_table(&head) {
            let state_bytes = state.read()?.as_ref().to_vec();
            let state_map = super::atoms::import_state(&state_bytes)?;
            let access = if factored_eager() {
                let atom_bytes = atoms.read()?.as_ref().to_vec();
                FactoredAccess::Eager(
                    catch_unwind(AssertUnwindSafe(|| {
                        super::factored::decode_factored_table(&atom_bytes, &state_map, limits)
                    }))
                    .map_err(|_| {
                        BinaryIoError::Native("factored coefficient import panicked".into())
                    })??,
                )
            } else {
                let atom_bytes: Arc<[u8]> = match atoms.whole_shared() {
                    Some(bytes) => bytes,
                    None => Arc::from(atoms.read()?.as_ref()),
                };
                FactoredAccess::OnDemand(
                    catch_unwind(AssertUnwindSafe(|| {
                        super::factored::OnDemandFactoredSection::new(
                            atom_bytes, &state_map, limits,
                        )
                    }))
                    .map_err(|_| {
                        BinaryIoError::Native("factored coefficient import panicked".into())
                    })??,
                )
            };
            return Ok(Self {
                state,
                atoms,
                frames: Vec::new(),
                limits,
                imported: Mutex::new(Imported {
                    state: Some(Arc::new(state_map)),
                    coefficients: BTreeMap::new(),
                }),
                factored: Some(access),
                retain: true,
            });
        }
        let mut source = ByteCursor::shared(&atoms);
        let count = source.length()?;
        limits.check_count(
            "coefficient table entries",
            count,
            limits.max_collection_entries,
        )?;
        if count > 0 {
            CoefficientId::try_from_index(count - 1)?;
        }
        if count
            > source.remaining()
                / (super::native::LENGTH_BYTES + super::native::NATIVE_ATOM_HEADER_BYTES + 1)
        {
            return Err(BinaryIoError::Invalid(
                "coefficient count exceeds remaining framing",
            ));
        }
        let mut frames = Vec::new();
        super::resource_array::<Range<usize>>(count)?;
        frames
            .try_reserve_exact(count)
            .map_err(|_| BinaryIoError::Allocation {
                resource: "coefficient frame index",
                requested: count,
            })?;
        for _ in 0..count {
            let length = source.length()?;
            check_limit("coefficient atom bytes", length, limits.max_atom_bytes)?;
            let start = source.position();
            if length <= super::native::NATIVE_ATOM_HEADER_BYTES {
                return Err(BinaryIoError::Invalid("invalid native atom frame"));
            }
            let header = source.take(super::native::NATIVE_ATOM_HEADER_BYTES)?;
            preflight_native_frame_header(header.as_ref(), length)?;
            source.skip(length - super::native::NATIVE_ATOM_HEADER_BYTES)?;
            frames.push(start..start + length);
        }
        if source.remaining() != 0 {
            return Err(BinaryIoError::Invalid("trailing coefficient table bytes"));
        }
        {
            let header_range = state.slice(0..state.len().min(6))?;
            let header = header_range.read()?;
            preflight_state_export(header.as_ref())?;
        }

        Ok(Self {
            state,
            atoms,
            frames,
            limits,
            imported: Mutex::new(Imported {
                state: None,
                coefficients: BTreeMap::new(),
            }),
            factored: None,
            retain: true,
        })
    }

    /// The table without retention of decoded coefficients (t162-export).
    pub fn without_retention(mut self) -> Self {
        self.retain = false;
        self
    }

    pub fn len(&self) -> usize {
        self.factored
            .as_ref()
            .map_or(self.frames.len(), FactoredAccess::len)
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub(crate) fn index_owned_bytes(&self) -> Result<usize, BinaryIoError> {
        self.frames
            .capacity()
            .checked_mul(std::mem::size_of::<Range<usize>>())
            .ok_or(BinaryIoError::Invalid(
                "coefficient frame index size overflow",
            ))
    }
    pub fn decoded_count(&self) -> Result<usize, BinaryIoError> {
        Ok(self
            .imported
            .lock()
            .map_err(|_| BinaryIoError::Native("lazy coefficient lock poisoned".into()))?
            .coefficients
            .len())
    }

    /// Successful native state imports retained by this shared table (zero or
    /// one). Failed imports do not install a state map.
    pub fn state_import_count(&self) -> Result<usize, BinaryIoError> {
        Ok(usize::from(
            self.imported
                .lock()
                .map_err(|_| BinaryIoError::Native("lazy coefficient lock poisoned".into()))?
                .state
                .is_some(),
        ))
    }
    /// batch 12c (lazy rule bodies): for an on-demand factored / shared
    /// section, the identity of coefficient `id`'s denominator
    /// ([`super::factored::OnDemandFactoredSection::denominator_key`]) and the
    /// denominator itself, decoded without the numerator; `None` for every
    /// other form (the caller then reads the whole coefficient).
    pub(crate) fn denominator_key(
        &self,
        id: CoefficientId,
    ) -> Result<Option<Vec<u8>>, BinaryIoError> {
        match &self.factored {
            Some(FactoredAccess::OnDemand(section)) => {
                section.denominator_key(id.index()).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// See [`Self::denominator_key`].
    pub(crate) fn denominator(
        &self,
        id: CoefficientId,
    ) -> Result<Option<crate::algebra::CoefficientPolynomial>, BinaryIoError> {
        match &self.factored {
            Some(FactoredAccess::OnDemand(section)) => section.denominator(id.index()).map(Some),
            _ => Ok(None),
        }
    }

    pub fn coefficient(&self, id: CoefficientId) -> Result<Arc<Coefficient>, BinaryIoError> {
        self.coefficient_with_admission(id, |_| Ok(()))
    }

    /// Check a newly decoded coefficient before retaining it. The callback runs
    /// under the table lock exactly once per successful first admission. Existing
    /// entries bypass it; callers must keep one fixed policy for a shared table.
    pub(crate) fn coefficient_with_admission(
        &self,
        id: CoefficientId,
        admit: impl FnOnce(&Coefficient) -> Result<(), BinaryIoError>,
    ) -> Result<Arc<Coefficient>, BinaryIoError> {
        if let Some(factored) = &self.factored {
            if id.index() >= factored.len() {
                return Err(BinaryIoError::Invalid("coefficient ID is outside table"));
            }
            if !self.retain {
                // batch 12c: nothing is cached, so no lock is needed (the
                // on-demand section caches its dictionary entries itself):
                // lazy rule bodies restore on several threads at once.
                let value = Arc::new(factored.get(id.index())?);
                admit(&value)?;
                return Ok(value);
            }
            if let Some(value) = self.lock_imported()?.coefficients.get(&id.index()) {
                return Ok(value.clone());
            }
            // The decode runs without the table lock: other entries of the
            // table (other rule bodies of the owner) decode meanwhile.
            #[cfg(test)]
            decode_pause::before_decode(self as *const Self as usize, id.index());
            let value = Arc::new(factored.get(id.index())?);
            return self.retain_once(id, value, admit);
        }
        let frame = self
            .frames
            .get(id.index())
            .ok_or(BinaryIoError::Invalid("coefficient ID is outside table"))?;
        let state = {
            let mut imported = self.lock_imported()?;
            if let Some(value) = imported.coefficients.get(&id.index()) {
                return Ok(value.clone());
            }
            if imported.state.is_none() {
                super::resource_allocation(self.state.len())?;
                imported.state = Some(Arc::new(
                    catch_unwind(AssertUnwindSafe(|| {
                        let state = self.state.read()?;
                        let mut source = super::structure::ResourceReader::new(state.as_ref());
                        let map =
                            State::import(&mut source, None).map_err(super::native_io_error)?;
                        if source.remaining() != 0 {
                            return Err(BinaryIoError::Invalid("trailing Symbolica state bytes"));
                        }
                        Ok(map)
                    }))
                    .map_err(|_| {
                        BinaryIoError::Native("native Symbolica state import panicked".into())
                    })??,
                ));
            }
            Arc::clone(imported.state.as_ref().expect("imported"))
        };
        // The decode runs without the table lock: other entries of the table
        // (other rule bodies of the owner) decode meanwhile.
        #[cfg(test)]
        decode_pause::before_decode(self as *const Self as usize, id.index());
        let frame_range = self.atoms.slice(frame.clone())?;
        let frame = frame_range.read()?;
        let value = Arc::new(super::atoms::decode_generated_frame(
            frame.as_ref(),
            &state,
            self.limits,
            false,
        )?);
        self.retain_once(id, value, admit)
    }

    fn lock_imported(&self) -> Result<std::sync::MutexGuard<'_, Imported>, BinaryIoError> {
        self.imported
            .lock()
            .map_err(|_| BinaryIoError::Native("lazy coefficient lock poisoned".into()))
    }

    /// A value decoded without the lock: returned as retained by a racing
    /// thread if one inserted it meanwhile, else admitted and (when the
    /// table retains) inserted, so `admit` runs once per retained entry.
    fn retain_once(
        &self,
        id: CoefficientId,
        value: Arc<Coefficient>,
        admit: impl FnOnce(&Coefficient) -> Result<(), BinaryIoError>,
    ) -> Result<Arc<Coefficient>, BinaryIoError> {
        let mut imported = self.lock_imported()?;
        if let Some(existing) = imported.coefficients.get(&id.index()) {
            return Ok(existing.clone());
        }
        admit(&value)?;
        if self.retain {
            super::resource_array::<(usize, Arc<Coefficient>)>(1)?;
            imported.coefficients.insert(id.index(), value.clone());
        }
        Ok(value)
    }
}

/// Test hook: pauses the first-use decode of one entry of one table until the
/// test releases it (tests only; one armed entry at a time, see the tests).
#[cfg(test)]
pub(crate) mod decode_pause {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    struct State {
        armed: Option<(usize, usize)>,
        entered: bool,
        released: bool,
    }

    static STATE: Mutex<State> = Mutex::new(State {
        armed: None,
        entered: false,
        released: false,
    });
    static CHANGED: Condvar = Condvar::new();

    fn state() -> std::sync::MutexGuard<'static, State> {
        STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Pause the next decode of entry `index` of the table at `table`.
    pub(crate) fn arm(table: usize, index: usize) {
        *state() = State {
            armed: Some((table, index)),
            entered: false,
            released: false,
        };
    }

    /// Whether the armed decode was entered within `timeout`.
    pub(crate) fn wait_entered(timeout: Duration) -> bool {
        let guard = state();
        let (guard, _) = CHANGED
            .wait_timeout_while(guard, timeout, |s| !s.entered)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.entered
    }

    /// Let the paused decode go on (and disarm).
    pub(crate) fn release() {
        let mut guard = state();
        guard.released = true;
        guard.armed = None;
        CHANGED.notify_all();
    }

    /// Called right before the first-use decode of entry `index` of `table`.
    pub(super) fn before_decode(table: usize, index: usize) {
        let mut guard = state();
        if guard.armed != Some((table, index)) || guard.entered {
            return;
        }
        guard.entered = true;
        CHANGED.notify_all();
        // Bounded: a test that never releases cannot hang the run.
        let _ = CHANGED
            .wait_timeout_while(guard, Duration::from_secs(60), |s| !s.released)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

#[cfg(test)]
mod decode_concurrency_tests {
    use super::*;
    use crate::persistence::{CoefficientId, CoefficientTableBuilder, DecodedCoefficientTable};
    use std::time::Duration;
    use symbolica::atom::AtomCore;
    use symbolica::prelude::{PolyVariable, Z};

    /// The two tests arm the one global pause hook: one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    /// A lazy table of three coefficients (frame or factored form) and the
    /// eagerly decoded values.
    fn table(factored: bool) -> (LazyDecodedCoefficientTable, Vec<Coefficient>) {
        let vars: Arc<Vec<PolyVariable>> = Arc::new(
            ["d", "n0", "n1"]
                .iter()
                .map(|s| PolyVariable::Symbol(symbolica::symbol!(*s)))
                .collect(),
        );
        let mut builder = CoefficientTableBuilder::new(BinaryIoLimits::default());
        for text in ["(d-4)*n0/(2*d-7)", "n1^2*(n0-1)/((d-3)*(d-5))", "-5"] {
            let value = symbolica::parse!(text).to_rational_polynomial(&Z, &Z, Some(vars.clone()));
            builder.intern(&value).unwrap();
        }
        let encoded = builder.finish().unwrap();
        let eager = DecodedCoefficientTable::import_generated(
            &encoded.state,
            &encoded.atoms,
            BinaryIoLimits::default(),
        )
        .unwrap();
        let values: Vec<Coefficient> = (0..eager.len())
            .map(|i| {
                eager
                    .coefficient(CoefficientId::try_from_index(i).unwrap())
                    .unwrap()
                    .clone()
            })
            .collect();
        let atoms = if factored {
            crate::persistence::encode_factored_table(&values).unwrap()
        } else {
            encoded.atoms.clone()
        };
        let lazy = LazyDecodedCoefficientTable::new(
            encoded.state.clone().into(),
            atoms.into(),
            BinaryIoLimits::default(),
        )
        .unwrap();
        (lazy, values)
    }

    /// While one thread decodes an entry of a table, another thread decodes
    /// another entry of the same table: the first-use decode does not hold
    /// the table's lock (rule bodies of one owner load in parallel).
    fn a_second_entry_decodes_while_the_first_is_decoding(factored: bool) {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (lazy, values) = table(factored);
        let lazy = Arc::new(lazy);
        decode_pause::arm(Arc::as_ptr(&lazy) as usize, 0);
        let first = {
            let lazy = Arc::clone(&lazy);
            std::thread::spawn(move || lazy.coefficient(CoefficientId::try_from_index(0).unwrap()))
        };
        assert!(
            decode_pause::wait_entered(Duration::from_secs(10)),
            "the decode of entry 0 was not reached"
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        let second = {
            let lazy = Arc::clone(&lazy);
            std::thread::spawn(move || {
                let value = lazy.coefficient(CoefficientId::try_from_index(1).unwrap());
                let _ = sender.send(());
                value
            })
        };
        let second_done = receiver.recv_timeout(Duration::from_secs(5)).is_ok();
        decode_pause::release();
        let first = first.join().unwrap().unwrap();
        let second = second.join().unwrap().unwrap();
        assert!(
            second_done,
            "entry 1 waited for the decode of entry 0: the table lock is held while decoding"
        );
        assert_eq!(*first, values[0]);
        assert_eq!(*second, values[1]);
        // Retained once: a later access returns the same value.
        let again = lazy
            .coefficient(CoefficientId::try_from_index(0).unwrap())
            .unwrap();
        assert!(Arc::ptr_eq(&again, &first));
        assert_eq!(lazy.decoded_count().unwrap(), 2);
    }

    #[test]
    fn a_frame_table_decodes_a_second_entry_while_the_first_is_decoding() {
        a_second_entry_decodes_while_the_first_is_decoding(false);
    }

    #[test]
    fn a_factored_table_decodes_a_second_entry_while_the_first_is_decoding() {
        a_second_entry_decodes_while_the_first_is_decoding(true);
    }
}
