//! order1: the order key of a walk priority as it is compared.
//!
//! A generated rule set orders its keys by a programmed order
//! ([`rustred_order::CompiledOrder`]). Its comparison of two retained keys
//! (`compare_excess`) validated both operands and re-summed every degree row
//! over every axis on each call; the walk's window sorts call it ~n log n
//! times per window. Here a programmed key's comparison is made ONCE, where
//! its priority is made: [`rustred_order::CompiledOrder::excess_rank_words`],
//! whose lexicographic word order is exactly `compare_excess`'s. Comparing
//! two priorities of one program is then a slice comparison of `u64`s.
//!
//! The program itself is interned process-wide by its canonical bytes
//! ([`ProgramEntry`], kept for the process): equal programs are one entry,
//! compared by address; distinct programs by their policies, as before. A
//! priority clone bumps one reference count (its words), not the program's
//! shared one.
//!
//! `RUSTRED_P_ORDER_RANK` (read once): unset / `on` = the rank words;
//! `off` = the retained [`ComplexityKey`] as before (comparison per call);
//! `check` = the rank words AND the retained key: every comparison of two
//! programmed priorities also runs the old comparison and panics if the two
//! differ (the order proof on whole runs). Every mode gives the same order.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

use crate::sector::{ComplexityKey, OrderingPolicy};

use super::engine::EngineHash;
use super::step::{OrderEntries, POrderKey};

/// `RUSTRED_P_ORDER_RANK`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RankMode {
    On,
    Off,
    Check,
}

pub(crate) fn rank_mode() -> RankMode {
    static MODE: OnceLock<RankMode> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("RUSTRED_P_ORDER_RANK").as_deref() {
        Ok("off" | "0" | "false") => RankMode::Off,
        Ok("check") => RankMode::Check,
        _ => RankMode::On,
    })
}

/// One distinct programmed order of the process (by canonical bytes).
pub(crate) struct ProgramEntry {
    policy: OrderingPolicy,
    /// A hash of the canonical bytes (the priority's `Hash`).
    hash: u64,
}

impl std::fmt::Debug for ProgramEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ProgramEntry({:016x})", self.hash)
    }
}

#[derive(Default)]
struct Registry {
    by_bytes: HashMap<Box<[u8]>, &'static ProgramEntry, EngineHash>,
    by_address: HashMap<usize, &'static ProgramEntry, EngineHash>,
    /// Every policy whose address is in `by_address`, kept alive so that
    /// its address is never reused by another program.
    keep: Vec<OrderingPolicy>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

thread_local! {
    static LOCAL: RefCell<HashMap<usize, &'static ProgramEntry, EngineHash>> =
        RefCell::new(HashMap::with_hasher(EngineHash));
}

/// The entry of a programmed policy (`None` for the others).
fn entry(policy: &OrderingPolicy) -> Option<&'static ProgramEntry> {
    let OrderingPolicy::ProgrammedUncutV1(payload) = policy else {
        return None;
    };
    let address = Arc::as_ptr(payload) as usize;
    if let Some(found) = LOCAL.with(|local| local.borrow().get(&address).copied()) {
        return Some(found);
    }
    let program = policy.program()?;
    let found = {
        let mut registry = registry().lock().unwrap_or_else(|e| e.into_inner());
        match registry.by_address.get(&address) {
            Some(&found) => found,
            None => {
                let bytes = program.canonical_bytes();
                let found = match registry.by_bytes.get(bytes) {
                    Some(&found) => found,
                    None => {
                        let mut hasher = EngineHash.build_hasher();
                        bytes.hash(&mut hasher);
                        let made: &'static ProgramEntry = Box::leak(Box::new(ProgramEntry {
                            policy: policy.clone(),
                            hash: hasher.finish(),
                        }));
                        registry.by_bytes.insert(bytes.into(), made);
                        made
                    }
                };
                registry.by_address.insert(address, found);
                registry.keep.push(policy.clone());
                found
            }
        }
    };
    LOCAL.with(|local| local.borrow_mut().insert(address, found));
    Some(found)
}

/// A programmed key's priority: its program and its rank words.
#[derive(Clone, Debug)]
pub(crate) struct ProgramRank {
    program: &'static ProgramEntry,
    words: Arc<[u64]>,
    /// `RUSTRED_P_ORDER_RANK=check`: the retained key, compared as before
    /// beside the words.
    check: Option<Arc<ComplexityKey>>,
}

impl ProgramRank {
    fn make(key: &ComplexityKey, mode: RankMode) -> Option<Self> {
        let policy_ref = key.policy();
        let program = entry(&policy_ref)?;
        let compiled = program.policy.program()?;
        let mut words = Vec::new();
        compiled
            .excess_rank_words(key.sector().active_bits(), key.index_excess(), &mut words)
            .ok()?;
        Some(Self {
            program,
            words: words.into(),
            check: (mode == RankMode::Check).then(|| Arc::new(key.clone())),
        })
    }

    fn cmp_unchecked(&self, other: &Self) -> Ordering {
        if std::ptr::eq(self.program, other.program) {
            self.words.cmp(&other.words)
        } else {
            // Distinct programs (distinct canonical bytes): the policy
            // decides, as `ComplexityKey::cmp` compares it first.
            self.program.policy.cmp(&other.program.policy)
        }
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        16 + 8 * self.words.len()
    }
}

impl PartialEq for ProgramRank {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.program, other.program) && self.words == other.words
    }
}

impl Eq for ProgramRank {}

impl Hash for ProgramRank {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.program.hash.hash(state);
        self.words.hash(state);
    }
}

impl PartialOrd for ProgramRank {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ProgramRank {
    fn cmp(&self, other: &Self) -> Ordering {
        let ordering = self.cmp_unchecked(other);
        if let (Some(a), Some(b)) = (&self.check, &other.check) {
            let expected = a.cmp(b);
            assert_eq!(
                ordering, expected,
                "RUSTRED_P_ORDER_RANK=check: rank words {:?} vs {:?} give {ordering:?}, the \
                 retained keys {a} vs {b} give {expected:?}",
                self.words, other.words
            );
        }
        ordering
    }
}

/// The order key of a walk priority, compared exactly as [`POrderKey`]:
/// `Lexicographic` before the complexity keys; a complexity key by its
/// policy first, then (one program) its rank words.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum POrder {
    Lexicographic(OrderEntries),
    /// A key of a policy without a program, a programmed key whose rank
    /// words could not be made, or every complexity key with
    /// `RUSTRED_P_ORDER_RANK=off`: compared as before.
    Complexity(Box<ComplexityKey>),
    /// A programmed key with its rank words.
    Program(ProgramRank),
}

impl POrder {
    pub(crate) fn new(order: POrderKey) -> Self {
        match order {
            POrderKey::Lexicographic(entries) => Self::Lexicographic(entries),
            POrderKey::Complexity(key) => match rank_mode() {
                RankMode::Off => Self::Complexity(Box::new(key)),
                mode => match ProgramRank::make(&key, mode) {
                    Some(rank) => Self::Program(rank),
                    None => Self::Complexity(Box::new(key)),
                },
            },
        }
    }

    /// rr-frontier diagnostics: heap bytes `[entries, shared]`.
    pub(crate) fn heap_bytes(&self) -> [usize; 2] {
        use crate::reduction::ordered_reduction::memstats::block;
        match self {
            Self::Lexicographic(entries) if entries.spilled() => {
                [block(entries.as_ptr(), entries.capacity()), 0]
            }
            Self::Lexicographic(_) => [0, 0],
            Self::Complexity(key) => [
                std::mem::size_of::<ComplexityKey>(),
                key.shared_heap_bytes(),
            ],
            Self::Program(rank) => [0, rank.heap_bytes()],
        }
    }
}

impl PartialOrd for POrder {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for POrder {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Program(a), Self::Program(b)) => a.cmp(b),
            (Self::Lexicographic(a), Self::Lexicographic(b)) => a.cmp(b),
            (Self::Lexicographic(_), _) => Ordering::Less,
            (_, Self::Lexicographic(_)) => Ordering::Greater,
            (Self::Complexity(a), Self::Complexity(b)) => a.cmp(b),
            (Self::Program(a), Self::Complexity(b)) => cross(a, b),
            (Self::Complexity(a), Self::Program(b)) => cross(b, a).reverse(),
        }
    }
}

/// A programmed key against a retained one: the policies decide as in
/// `ComplexityKey::cmp`. Equal policies here mean that one programmed key of
/// the program has no rank words (a key `compare_excess` refuses): the old
/// comparison panicked on it, and so does this one.
fn cross(program: &ProgramRank, retained: &ComplexityKey) -> Ordering {
    let ordering = program.program.policy.cmp(&retained.policy());
    assert_ne!(
        ordering,
        Ordering::Equal,
        "keys retain validated i64-derived coordinates"
    );
    ordering
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use rustred_order::{
        CompiledOrder, CoordinateGroups, DegreeRow, Direction, Limits, OrderDescriptor,
    };

    use super::{POrder, ProgramRank, RankMode};
    use crate::propagator::step::{OrderEntries, POrderKey};
    use crate::sector::{CoordinatePriority, CoordinatePriorityLimits, OrderingPolicy};

    const ARITY: usize = 6;

    struct Mix(u64);

    impl Mix {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn permutation(&mut self) -> Vec<usize> {
            let mut p: Vec<usize> = (0..ARITY).collect();
            for i in (1..ARITY).rev() {
                p.swap(i, self.below(i as u64 + 1) as usize);
            }
            p
        }
    }

    fn program(mix: &mut Mix, two_sided: bool) -> CompiledOrder {
        let row = |mix: &mut Mix| DegreeRow {
            active: (0..ARITY).map(|_| mix.below(3)).collect(),
            inactive: (0..ARITY).map(|_| mix.below(3)).collect(),
        };
        let mut descriptor = OrderDescriptor {
            pre_support_degree_rows: (0..mix.below(2)).map(|_| row(mix)).collect(),
            support_weights: (0..ARITY).map(|_| mix.below(4)).collect(),
            support_priority: mix.permutation(),
            degree_rows: vec![
                row(mix),
                DegreeRow {
                    active: vec![1; ARITY],
                    inactive: vec![1; ARITY],
                },
            ],
            coordinate_priority: mix.permutation(),
            coordinate_groups: [
                CoordinateGroups::ActiveFirst,
                CoordinateGroups::InactiveFirst,
                CoordinateGroups::Interleaved,
            ][mix.below(3) as usize],
            active_direction: [Direction::Ascending, Direction::Descending][mix.below(2) as usize],
            inactive_direction: [Direction::Ascending, Direction::Descending]
                [mix.below(2) as usize],
            two_sided: Vec::new(),
        };
        if two_sided {
            descriptor.two_sided = vec![false; ARITY];
            descriptor.two_sided[ARITY - 1] = true;
        }
        CompiledOrder::compile(descriptor, Limits::default()).unwrap()
    }

    /// Policies of every kind: legacy (with and without a coordinate
    /// priority), several programs, and one program twice (two payloads
    /// with the same canonical bytes).
    fn policies(mix: &mut Mix) -> Vec<OrderingPolicy> {
        let priority = CoordinatePriority::try_new(
            ARITY,
            &mix.permutation(),
            CoordinatePriorityLimits::default(),
        )
        .unwrap();
        let mut out = vec![
            OrderingPolicy::RustRedUnshiftedV1,
            OrderingPolicy::SpiredUncutV1,
            OrderingPolicy::try_with_coordinate_priority(&priority).unwrap(),
            OrderingPolicy::try_spired_with_coordinate_priority(&priority).unwrap(),
        ];
        for two_sided in [false, false, true] {
            let compiled = program(mix, two_sided);
            out.push(OrderingPolicy::try_programmed(compiled.clone()).unwrap());
            out.push(OrderingPolicy::try_programmed(compiled).unwrap());
        }
        out
    }

    fn keys(mix: &mut Mix, policies: &[OrderingPolicy]) -> Vec<POrderKey> {
        let mut out = Vec::new();
        for _ in 0..12 {
            let entries: OrderEntries = (0..mix.below(6)).map(|_| mix.below(5) as i64 - 2).collect();
            out.push(POrderKey::Lexicographic(entries));
        }
        for policy in policies {
            for _ in 0..30 {
                let indices: Vec<i64> = (0..ARITY).map(|_| mix.below(5) as i64 - 2).collect();
                out.push(POrderKey::Complexity(policy.complexity_key(&indices).unwrap()));
                // A near twin: one index one higher.
                let mut twin = indices.clone();
                twin[mix.below(ARITY as u64) as usize] += 1;
                out.push(POrderKey::Complexity(policy.complexity_key(&twin).unwrap()));
            }
        }
        out
    }

    fn rank(order: &POrderKey, mode: RankMode) -> POrder {
        match order {
            POrderKey::Complexity(key) if mode != RankMode::Off => match ProgramRank::make(key, mode) {
                Some(rank) => POrder::Program(rank),
                None => POrder::Complexity(Box::new(key.clone())),
            },
            POrderKey::Complexity(key) => POrder::Complexity(Box::new(key.clone())),
            POrderKey::Lexicographic(entries) => POrder::Lexicographic(entries.clone()),
        }
    }

    #[test]
    fn rank_words_order_and_equality_equal_the_retained_keys_for_every_policy() {
        let mut mix = Mix(0x6f72_6465_7231_0001);
        let mut programmed = 0usize;
        for _ in 0..6 {
            let policies = policies(&mut mix);
            let old = keys(&mut mix, &policies);
            for mode in [RankMode::On, RankMode::Off, RankMode::Check] {
                let new: Vec<POrder> = old.iter().map(|key| rank(key, mode)).collect();
                programmed += new.iter().filter(|o| matches!(o, POrder::Program(_))).count();
                for (a, (oa, na)) in old.iter().zip(&new).enumerate() {
                    for (ob, nb) in old.iter().zip(&new).skip(a) {
                        let expected = oa.cmp(ob);
                        assert_eq!(na.cmp(nb), expected, "{oa:?} vs {ob:?} ({mode:?})");
                        assert_eq!(nb.cmp(na), expected.reverse());
                        assert_eq!(na == nb, oa == ob, "{oa:?} vs {ob:?} ({mode:?})");
                        if na == nb {
                            use std::hash::BuildHasher;
                            let hash = crate::propagator::engine::EngineHash;
                            assert_eq!(hash.hash_one(na), hash.hash_one(nb));
                        }
                        if expected == Ordering::Equal {
                            assert_eq!(na, nb);
                        }
                    }
                }
            }
        }
        assert!(programmed > 1000, "{programmed}");
    }

    #[test]
    fn equal_programs_share_one_entry_and_distinct_programs_compare_by_policy() {
        let mut mix = Mix(7);
        let compiled = program(&mut mix, false);
        let a = OrderingPolicy::try_programmed(compiled.clone()).unwrap();
        let b = OrderingPolicy::try_programmed(compiled).unwrap();
        let ka = a.complexity_key(&[1, 1, 0, 2, -1, 1]).unwrap();
        let kb = b.complexity_key(&[1, 1, 0, 2, -1, 1]).unwrap();
        let (ra, rb) = (
            ProgramRank::make(&ka, RankMode::On).unwrap(),
            ProgramRank::make(&kb, RankMode::On).unwrap(),
        );
        assert!(std::ptr::eq(ra.program, rb.program));
        assert_eq!(ra, rb);
        let other = OrderingPolicy::try_programmed(program(&mut mix, false)).unwrap();
        let kc = other.complexity_key(&[1, 1, 0, 2, -1, 1]).unwrap();
        let rc = ProgramRank::make(&kc, RankMode::On).unwrap();
        assert_eq!(rc.cmp(&ra), kc.cmp(&ka));
        assert_ne!(rc.cmp(&ra), Ordering::Equal);
    }
}
