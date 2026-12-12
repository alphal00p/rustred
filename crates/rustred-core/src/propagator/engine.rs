//! The Ordered adapter of the p library (owner: M2-T6 rr-plib).
//!
//! A scheduled identity is `Route` (presentation, view) or `Apply` (owner class,
//! view), where the view holds the powers of the presentation (its own arity)
//! and the [`P_GAMMA_TAG_WIDTH`] dense slots of the absolute Gamma tag, so
//! different tags never merge. Views and terminal keys of one library are
//! padded with zeros to one width: a step-cache shard stores one identity width
//! ([`ORDERED_STEP_CACHE_SCHEMA`] layout), and a step mixes presentations and
//! terminals.
//!
//! Phases follow the number of lines `t` of the support, descending: `Route(t)`
//! then `Apply(t)`. The owners of one `t` share `Apply(t)`, ordered by node rank
//! and then by the owner's order key ([`PLaneStep::order_key`]). A Route step
//! is a zero proof, the census route onto the owner, or nothing at all on an
//! owner sector; an Apply step is the owner's lane program. The support of a
//! key always holds the forced eps axes of its presentation, so a key with an
//! eps power `<= 0` stays in its full sector.
//!
//! Steps are pure functions of the key and the library: the scheduler computes
//! them ahead of time on its workers, and the step cache records them (shards
//! `(stage, t, class)`, the class of a Route shard being the presentation).
//!
//! [`PLaneStep::order_key`]: super::step::PLaneStep::order_key
//! [`ORDERED_STEP_CACHE_SCHEMA`]: crate::reduction::ORDERED_STEP_CACHE_SCHEMA
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock, RwLock};

use smallvec::SmallVec;

use crate::algebra::{Coefficient, CoefficientContext, ExactAlgebraError};
use crate::family::IntegralKey;
use crate::reduction::ordered_reduction::step_cache::codec::NodeStage;
use crate::reduction::ordered_reduction::step_terms::{StepTerms, TermsForm, terms_form};
use crate::reduction::ordered_reduction::step_cache::failure;
use crate::reduction::ordered_reduction::step_cache::kernel::{
    ConcurrentStepCacheKernel, OrderedStepCacheKernel, run_with_step_cache_and_options,
};
use crate::reduction::ordered_reduction::{
    CompactPowers, ConcurrentOrderedKernel, FrontierKey, OrderedKernel, OrderedKeyStage,
    OrderedOutput, OrderedPhaseBoundary, OrderedPhaseDescriptor, OrderedPhaseEvent,
    OrderedPosition, OrderedProfile, OrderedStep, OrderedStepper, StoredKey,
};
use crate::reduction::{
    OrderedSchedulerOptions, OrderedStepCache, OrderedStepShard, OrderedStepStage,
    OrderedWeightArithmetic, ReductionError, ReductionLimits, ReductionRequest,
    ReductionStatistics,
};
use crate::sector::Mask;
use crate::sector::symmetry::integral_transport::{self, ExpansionLimits, Prepared};
use crate::sector::symmetry::{self, CoefficientMatrix, MomentumMap};
use crate::solver::{CandidateOrderedPhaseKind, CandidateOrderedReductionProgress};

#[cfg(test)]
use super::census::PSectorFate;
use super::census::SignedAffineLoopMap;
use super::census_compact::{CensusFate, CompactCensus};
use super::error::PError;
use super::lane::{LaneRoles, OwnerLane};
use super::library::{OwnerProgram, PInspector, PLibrary, POwner};
use super::orbit::{OwnerOrbit, owner_orbit, routed_orbit};
use super::order_rank::POrder;
use super::path_census::{
    PCensusAgg, PCensusKind, PCensusOwner, PPathCensus, PRouteRecord, PStepRecord,
};
use super::presentation::Presentation;
use super::step::{
    OrderEntries, PChild, PKeyView, PStage, PStepContext, PStepOut, default_order_key,
};
use super::tag::GammaTag;
use super::terminal::PTerminalCodec;
use super::{OwnerClassId, P_GAMMA_TAG_WIDTH, PTerminalId, PresentationId};

/// The slots of a view decoded on the stack (no heap for the 4L and 5L
/// libraries: 30 and 36 slots).
pub(crate) type ViewSlots = SmallVec<[i64; 64]>;

/// rr-alloc: the view of a p key (`powers ++ dense tag ++ zeros`, see the
/// module docs) stored inline as `i8` slots ([`CompactPowers`], a heap form
/// only for a slot outside `i8` or a library wider than its inline
/// capacity), so building, cloning, packing and unpacking a key allocates
/// nothing. Equality, order and hash are those of the slot sequence, exactly
/// as for the `IntegralKey` it replaces (`Vec<i64>` order and hash); the
/// `IntegralKey` itself is built only on demand ([`Self::integral`]: phase
/// inspection and the step cache) and kept.
#[derive(Clone, Debug)]
pub(crate) struct PView {
    packed: CompactPowers,
    integral: OnceLock<IntegralKey>,
}

impl PView {
    fn new(slots: &[i64]) -> Self {
        Self {
            packed: CompactPowers::new(slots, false),
            integral: OnceLock::new(),
        }
    }

    fn from_integral(key: IntegralKey) -> Self {
        Self {
            packed: CompactPowers::new(key.powers(), false),
            integral: OnceLock::from(key),
        }
    }

    /// The slots, decoded.
    #[inline(always)]
    pub(crate) fn slots(&self) -> ViewSlots {
        let mut slots = ViewSlots::new();
        self.packed.decode_into(&mut slots);
        slots
    }

    /// fwd-opt: the slots decoded into the caller's `out` (no 520-byte
    /// `ViewSlots` move per call, which the hot paths paid as a `memmove`).
    #[inline(always)]
    pub(crate) fn slots_into(&self, out: &mut ViewSlots) {
        self.packed.decode_into(out);
    }

    /// The view as an `IntegralKey`, built on first use.
    pub(crate) fn integral(&self) -> &IntegralKey {
        self.integral.get_or_init(|| {
            IntegralKey::try_from_preallocated(self.packed.to_vec()).expect("a view is nonempty")
        })
    }
}

impl PartialEq for PView {
    fn eq(&self, other: &Self) -> bool {
        self.packed == other.packed
    }
}

impl Eq for PView {}

impl PartialOrd for PView {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PView {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.packed.cmp_powers(&other.packed)
    }
}

impl std::hash::Hash for PView {
    /// The hash of the slot slice, as `IntegralKey`'s.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let mut slots = ViewSlots::new();
        self.slots_into(&mut slots);
        slots.as_slice().hash(state);
    }
}

/// One scheduled identity of a p reduction.
///
/// eng-stage: `Stage` exists only with [`route_staged_requested`]: a Route
/// key part-way through its staged transport (see [`StageCell`]). The
/// variant order of the derived `Hash` keeps `Route` and `Apply` where they
/// were; the order (`Ord`) is `Route < Stage < Apply`, as the packed form
/// compares.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PKey {
    Route {
        presentation: PresentationId,
        view: PView,
    },
    Apply {
        class: OwnerClassId,
        view: PView,
    },
    /// The routed sector `cell` (an index of the engine's census table,
    /// [`PEngine::stage_source`]) with `view` = the owner presentation's
    /// powers so far, then the exponents of the source's non-support slots
    /// not substituted yet (in slot order), then the tag slots without their
    /// trailing zeros. Never a terminal, a census sector or an orbit
    /// element; never stored in a step cache or a resume state.
    Stage {
        cell: u32,
        view: PView,
    },
}

impl PKey {
    /// The variant in the key order: Route, Stage, Apply.
    fn order_rank(&self) -> u8 {
        match self {
            PKey::Route { .. } => 0,
            PKey::Stage { .. } => 1,
            PKey::Apply { .. } => 2,
        }
    }
}

impl PartialOrd for PKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PKey {
    /// The variant (Route, Stage, Apply), then its id, then the powers: for
    /// Route and Apply keys exactly the order derived before eng-stage.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (
                PKey::Route {
                    presentation: a,
                    view: x,
                },
                PKey::Route {
                    presentation: b,
                    view: y,
                },
            ) => a.cmp(b).then_with(|| x.cmp(y)),
            (PKey::Apply { class: a, view: x }, PKey::Apply { class: b, view: y }) => {
                a.cmp(b).then_with(|| x.cmp(y))
            }
            (PKey::Stage { cell: a, view: x }, PKey::Stage { cell: b, view: y }) => {
                a.cmp(b).then_with(|| x.cmp(y))
            }
            _ => self.order_rank().cmp(&other.order_rank()),
        }
    }
}

/// eng-stage: the packed id of a Stage key of cell `c` is `STAGE_ID | c`;
/// Route ids are presentation ids (`u32`), so the two never meet.
const STAGE_ID: u64 = 1 << 32;

/// eng-stage: the staged Route, THE DEFAULT since memint1's batch 2
/// (`RUSTRED_P_ROUTE_STAGED=0|off|false` turns it off; unset or any other
/// value: on): every Route step of a key with at least two numerator powers
/// on a routed sector is done in stages, one power of one source numerator
/// slot per stage over the whole population of its sector ([`StageCell`]);
/// identical intermediates merge on the frontier. The children of every Route
/// phase, with their weights, are those of the one-step transport; the
/// recorded trace is not (11-18 % fewer operations on the five-loop keys,
/// rows byte-identical). The library's step identity carries
/// `P_ROUTE_STAGED=on` while it is on, so step caches and saved states of
/// the two settings never mix. Read once per process.
pub(crate) fn route_staged_requested() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("RUSTRED_P_ROUTE_STAGED").as_deref(),
            Ok("0" | "off" | "false")
        )
    })
}

/// `PKey` packed in a `Packed` frontier (rr-frontier): the presentation or
/// class id, and the powers inline with the variant as the tag (`Apply`).
/// eng-stage: a Stage key has no tag and the id `STAGE_ID | cell`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PackedPKey {
    id: u64,
    view: CompactPowers,
}

impl PackedPKey {
    /// eng-stage: whether this is a packed Stage key.
    fn is_stage(&self) -> bool {
        !self.view.tag() && self.id >= STAGE_ID
    }
}

impl FrontierKey for PKey {
    type Packed = PackedPKey;
    fn pack(&self) -> PackedPKey {
        match self {
            PKey::Route { presentation, view } => PackedPKey {
                id: u64::from(presentation.0),
                view: view.packed.with_tag(false),
            },
            PKey::Apply { class, view } => PackedPKey {
                id: class.0,
                view: view.packed.with_tag(true),
            },
            PKey::Stage { cell, view } => PackedPKey {
                id: STAGE_ID | u64::from(*cell),
                view: view.packed.with_tag(false),
            },
        }
    }
    fn unpack(packed: &PackedPKey) -> PKey {
        let view = PView {
            packed: packed.view.with_tag(false),
            integral: OnceLock::new(),
        };
        if packed.view.tag() {
            PKey::Apply {
                class: OwnerClassId(packed.id),
                view,
            }
        } else if packed.is_stage() {
            PKey::Stage {
                cell: u32::try_from(packed.id - STAGE_ID).expect("a packed stage cell is a u32"),
                view,
            }
        } else {
            PKey::Route {
                presentation: PresentationId(
                    u32::try_from(packed.id).expect("a packed presentation id is a u32"),
                ),
                view,
            }
        }
    }
    /// The order of `PKey`: `Route` (ids below [`STAGE_ID`]) before `Stage`
    /// before `Apply`, then the id, then the powers.
    fn cmp_packed(a: &PackedPKey, b: &PackedPKey) -> std::cmp::Ordering {
        a.view
            .tag()
            .cmp(&b.view.tag())
            .then(a.id.cmp(&b.id))
            .then_with(|| a.view.cmp_powers(&b.view))
    }
    fn packed_heap_bytes(packed: &PackedPKey) -> usize {
        packed.view.heap_bytes()
    }
}

/// Position inside one phase, larger first: the node rank of the owner, then
/// the owner's order key. Route keys have no descent inside their phase.
/// order1: the order key as compared ([`POrder`]: a programmed order's key
/// as its rank words, made once here; the same order as
/// [`super::step::POrderKey`]'s).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct PPriority {
    rank: u32,
    order: POrder,
}

/// memlow1: the release of lazy programs by phase, ON by default;
/// `RUSTRED_P_RELEASE_PROGRAMS_BY_PHASE=0|off|false` turns it off (see
/// `PKernel::programs_at_phase_end`).
fn release_programs_by_phase() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("RUSTRED_P_RELEASE_PROGRAMS_BY_PHASE").as_deref(),
            Ok("0" | "off" | "false")
        )
    })
}

/// walk1 (lever A): release the memo state of each finished Apply phase
/// (`PKernel::memos_at_phase_end`); `RUSTRED_P_RELEASE_MEMOS_BY_PHASE=0|off|false`:
/// not (the memos then live until the forward end, as before).
fn release_memos_by_phase() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("RUSTRED_P_RELEASE_MEMOS_BY_PHASE").as_deref(),
            Ok("0" | "off" | "false")
        )
    })
}

/// walk1 (batch-5 WK-1b): the release of the memo state of each finished
/// OWNER inside an Apply phase (`PKernel::memos_at_owner_change`), with lever
/// A's release by phase; `RUSTRED_P_RELEASE_MEMOS_BY_OWNER=0|off|false`: not
/// (the memos of the running Apply phase then live until its end).
fn release_memos_by_owner() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("RUSTRED_P_RELEASE_MEMOS_BY_OWNER").as_deref(),
            Ok("0" | "off" | "false")
        )
    })
}

/// walk1 (batch-5 WK-1b): the lowest owner rank stepped so far in the
/// current Apply phase. `Apply(t)` steps its owners by descending node rank
/// ([`PPriority`]: ranks are unique), and no step of `Apply(t)` makes a key
/// of another owner of `t` lines: a child on the owner's support is a key of
/// the same class, any other child has fewer lines (a Route key, or an Apply
/// key of a later phase). So an owner ranked above a stepped key of its
/// phase is done for the rest of the walk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct OwnerMark(Option<(usize, u32)>);

impl OwnerMark {
    /// Note a stepped Apply key of `rank` in `phase`: true when it lies below
    /// every owner stepped before in that phase (one owner or more is done).
    /// The first key of a phase finishes nothing; a key at or above the mark
    /// (the same owner, or out of order) moves nothing.
    fn passes(&mut self, phase: usize, rank: u32) -> bool {
        match self.0 {
            Some((at, low)) if at == phase => {
                if rank < low {
                    self.0 = Some((phase, rank));
                    true
                } else {
                    false
                }
            }
            _ => {
                self.0 = Some((phase, rank));
                false
            }
        }
    }
}

/// walk1 (batch-5 WK-1b): what the releases at owner changes gave back in the
/// running Apply phase (reported at its end with `RUSTRED_P_CACHE_REPORT=1`).
#[derive(Clone, Copy, Debug, Default)]
struct OwnerReleases {
    changes: u64,
    insertion: u64,
    insertion_bytes: u64,
    kernel: u64,
    kernel_bytes: u64,
    seconds: f64,
}

/// `Route(t)` and `Apply(t)` of `t` lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PhasePlan {
    max_lines: usize,
}

impl PhasePlan {
    fn route(self, t: usize) -> usize {
        2 * (self.max_lines - t)
    }

    fn apply(self, t: usize) -> usize {
        self.route(t) + 1
    }

    fn count(self) -> usize {
        self.apply(0) + 1
    }

    fn describe(self, phase: usize) -> OrderedPhaseDescriptor<'static> {
        let kind = if phase.is_multiple_of(2) {
            CandidateOrderedPhaseKind::Routing
        } else {
            CandidateOrderedPhaseKind::Reduction
        };
        OrderedPhaseDescriptor {
            kind,
            support: Some(self.max_lines.saturating_sub(phase / 2)),
            ..Default::default()
        }
    }
}

/// What the adapter reads of one presentation on every key.
struct Shape {
    arity: usize,
    lines: u64,
    forced: u64,
}

impl Shape {
    fn new(presentation: &Presentation) -> Self {
        Self {
            arity: presentation.slots.len(),
            lines: presentation
                .lines()
                .fold(0, |mask, (slot, _)| mask | 1 << slot),
            forced: presentation.forced_axes(),
        }
    }

    /// `raw | forced` of `powers`.
    fn support(&self, powers: &[i64]) -> u64 {
        powers
            .iter()
            .enumerate()
            .filter(|&(_, &power)| power > 0)
            .fold(self.forced, |mask, (slot, _)| mask | 1 << slot)
    }

    fn line_count(&self, support: u64) -> usize {
        (support & self.lines).count_ones() as usize
    }
}

struct OwnerSlot {
    presentation: PresentationId,
    support: u64,
    t: usize,
    rank: u32,
}

/// fwd-opt: one once-per-process setup of the engine or the library that the
/// steps of a request will need ([`PEngine::warm_tasks`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WarmTask {
    /// The owner's lane program ([`POwner::program`]).
    Program(OwnerClassId),
    /// The automorphisms of the owner's sector.
    OwnerOrbit(OwnerClassId),
    /// The compiled route of a routed sector (and its automorphisms when
    /// Route keys are canonicalised).
    Route(PresentationId, u64),
    /// The automorphisms of a presentation's whole line set.
    PresentationOrbit(PresentationId),
}

/// `RUSTRED_P_WARM_LEVELS=n` (fwd-opt; default 1 in batch 6): setup tasks only for
/// sectors with at least `top - n` lines (`top`: the most lines of a
/// reached presentation). The first phases have few keys and wait for their
/// setup one step at a time; later phases have enough parallel steps to
/// hide theirs, where tasks for sectors no step needs would only compete
/// (measured at 16 threads on NO3 L4_d2_r8: every level warmed cost +220 MB
/// and slowed the scheduler; 3 levels cost +11..+25 % RSS on NO1-NO3, 2
/// levels +1..+10 % for about the same time). Batch 6 ships 1: the final
/// fwd-opt queue measured 2 levels at +15/+16 % RSS on NO2/NO1 (over the
/// +10 % bar); 1 level keeps RSS near the setup-free b7 line (+7..+9 %).
fn warm_levels() -> usize {
    static LEVELS: OnceLock<usize> = OnceLock::new();
    *LEVELS.get_or_init(|| {
        std::env::var("RUSTRED_P_WARM_LEVELS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1)
    })
}

/// `RUSTRED_P_WARM_MAX=n` (fwd-opt): at most `n` setup tasks per request
/// (default 4096; the most lines first).
fn warm_max() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("RUSTRED_P_WARM_MAX")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4096)
    })
}

/// Where a Route key goes.
enum Sector<'e> {
    Zero,
    /// The owner sector itself.
    Owner(OwnerClassId),
    Routed {
        class: OwnerClassId,
        map: &'e SignedAffineLoopMap,
    },
}

/// Per sector: the arities of the owners that its reductions can need.
type NeededArities = FastMap<(PresentationId, u64), Arc<BTreeSet<usize>>>;

/// Scheduling tables of one library and its lazily compiled routes; pure
/// functions of the library, built on its first reduction.
/// A lazily searched and authenticated automorphism group (M5 R0 A2).
type OrbitCell = super::memo::Memo<Arc<OwnerOrbit>>;

/// fwd-opt: a fast deterministic hasher for the engine's sector and owner
/// tables (looked up several times per child of every step; the tables are
/// only read by key, never iterated in order).
#[derive(Clone, Copy, Default)]
pub(crate) struct EngineHash;

pub(crate) struct EngineHasher(u64);

impl std::hash::Hasher for EngineHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }
    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.write_u64(u64::from(value));
    }
    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.write_u64(u64::from(value));
    }
    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        // A final avalanche: the table uses the top and the low bits.
        let x = self.0;
        (x ^ (x >> 29)).wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ (x >> 32)
    }
}

impl std::hash::BuildHasher for EngineHash {
    type Hasher = EngineHasher;
    #[inline]
    fn build_hasher(&self) -> EngineHasher {
        EngineHasher(0)
    }
}

type FastMap<K, V> = std::collections::HashMap<K, V, EngineHash>;

pub(crate) struct PEngine {
    shapes: Vec<Shape>,
    /// Slots of every view and terminal key of this library.
    width: usize,
    /// Terminals of this library: ids at or above it name nothing.
    terminals: usize,
    phases: PhasePlan,
    owners: FastMap<OwnerClassId, OwnerSlot>,
    owner_sectors: FastMap<(PresentationId, u64), OwnerClassId>,
    /// memlow2: the library's census in its compact form: the fate of a
    /// sector by a table lookup (`None`: zero; `Some(i)`: routed by the owner
    /// fate `i`), with no map over every sector.
    census: Arc<CompactCensus>,
    /// The compiled route of every non-zero sector, by its owner fate index.
    routes: Vec<super::memo::Memo<Prepared>>,
    /// The verified automorphisms of each owner sector, found on the owner's
    /// first canonicalised key (M5 R0 A2).
    orbits: FastMap<OwnerClassId, OrbitCell>,
    /// The same for every routed sector, carried over from its owner, by its
    /// owner fate index (the cells of owner sectors are not used).
    route_orbits: Vec<OrbitCell>,
    /// The verified automorphisms of the whole line set of each presentation
    /// (indexed by presentation id): they move a Route key across the
    /// subsectors of its presentation, as the vacuum reducer's one family
    /// group does for every key.
    presentation_orbits: Vec<OrbitCell>,
    /// rr-alloc: the id of this engine in the per-thread route memo.
    uid: u64,
    /// eng-stage: the tables of the staged route transport, `None` unless
    /// [`route_staged_requested`].
    stage: Option<StageTables>,
    /// [`Self::needed_arities`] of the sectors that were asked for.
    arities: RwLock<NeededArities>,
}

/// eng-stage: one term of one power of a source numerator slot's affine
/// form in the owner's slots: `D'_slot` (or the constant, `slot: None`)
/// with its exact coefficient and that coefficient's index in the engine's
/// stage coefficient table (its light handle).
struct StageTerm {
    slot: Option<usize>,
    coefficient: Coefficient,
    index: u32,
}

/// eng-stage: the staged transport of one routed sector (a *cell*): a key
/// `prod_{j in s} D_j^{a_j} prod_{v not in s} D_v^{-e_v}` of the sector is
/// `base * prod_v F_v^{e_v}` in the owner's slots (`F_v` the affine form of
/// source slot `v`, [`Prepared::factor_expansion`]); a stage multiplies by
/// ONE power of the next variable, in `order` (fewest terms of `F_v` first,
/// ties by slot), the top power first. A function of the route map only.
struct StageCell {
    class: OwnerClassId,
    owner_presentation: PresentationId,
    owner_support: u64,
    owner_arity: usize,
    /// The source slots outside the support, increasing: the variables.
    vars: Box<[usize]>,
    /// The substitution order (indices into `vars`).
    order: Box<[usize]>,
    /// One power of each variable (indexed like `vars`).
    terms: Box<[Box<[StageTerm]>]>,
}

/// eng-stage: the subsets of an owner support that are census-Zero together
/// with all their own subsets (the forced axes always present), as a bit set
/// over the subsets of the support's other slots `free`.
struct HereditaryZero {
    free: Box<[usize]>,
    set: Box<[u64]>,
}

impl HereditaryZero {
    fn contains(&self, support: u64) -> bool {
        let mut index = 0_usize;
        for (bit, &slot) in self.free.iter().enumerate() {
            index |= ((support >> slot & 1) as usize) << bit;
        }
        self.set[index >> 6] >> (index & 63) & 1 == 1
    }
}

/// eng-stage: built in [`PEngine::new`] when the staged transport is
/// requested; the cells and zero tables are filled on first use.
struct StageTables {
    /// By cell: the owner fate index of its routed sector in the census.
    cells: Vec<OnceLock<Arc<StageCell>>>,
    hereditary: FastMap<OwnerClassId, OnceLock<Option<Arc<HereditaryZero>>>>,
    /// The distinct coefficients of the cells' terms (light handles name
    /// them by index); append-only for the engine's life.
    coefficients: std::sync::RwLock<(
        Vec<Coefficient>,
        std::collections::HashMap<Coefficient, u32>,
    )>,
}

impl PEngine {
    /// helper-vh2 B3: lazily built per-library state held by the engine:
    /// prepared routes and authenticated orbits (built / cells).
    pub(crate) fn retained(&self) -> serde_json::Value {
        let built = |cells: &mut dyn Iterator<Item = bool>| cells.filter(|b| *b).count();
        serde_json::json!({
            "routes_prepared": built(&mut self.routes.iter().map(|c| c.get().is_some())),
            "routes": self.routes.len(),
            "owner_orbits": built(&mut self.orbits.values().map(|c| c.get().is_some())),
            "route_orbits": built(&mut self.route_orbits.iter().map(|c| c.get().is_some())),
            "presentation_orbits": built(&mut self.presentation_orbits.iter().map(|c| c.get().is_some())),
        })
    }

    /// helper-vh2 B3: drop every prepared route and orbit (rebuilt on use;
    /// they are pure functions of the library). Returns the cells dropped.
    pub(crate) fn release(&mut self) -> usize {
        let mut dropped = 0;
        for cell in &mut self.routes {
            dropped += usize::from(cell.take().is_some());
        }
        for cell in self.orbits.values_mut() {
            dropped += usize::from(cell.take().is_some());
        }
        for cell in &mut self.route_orbits {
            dropped += usize::from(cell.take().is_some());
        }
        for cell in &mut self.presentation_orbits {
            dropped += usize::from(cell.take().is_some());
        }
        // eng-stage: the cells and zero tables (rebuilt on use); the
        // coefficient table stays (light handles of later requests).
        if let Some(stage) = &mut self.stage {
            for cell in &mut stage.cells {
                dropped += usize::from(cell.take().is_some());
            }
            for cell in stage.hereditary.values_mut() {
                dropped += usize::from(cell.take().is_some());
            }
        }
        dropped
    }

    pub(crate) fn new(library: &PLibrary) -> Result<Self, PError> {
        Self::with_staging(library, route_staged_requested())
    }

    /// eng-stage: [`Self::new`] with the staged route transport's tables
    /// (`staged`) or without them (today's engine).
    pub(crate) fn with_staging(library: &PLibrary, staged: bool) -> Result<Self, PError> {
        let shapes: Vec<Shape> = library
            .presentations()
            .iter()
            .map(|presentation| Shape::new(presentation))
            .collect();
        let max_lines = shapes
            .iter()
            .map(|shape| shape.lines.count_ones() as usize)
            .max()
            .unwrap_or(0);
        let max_arity = shapes.iter().map(|shape| shape.arity).max().unwrap_or(0);
        // Parents first: the DAG lists more lines and more loops first, and a
        // larger rank is reduced first. Rank ties cannot happen.
        let census = Arc::clone(library.census_compact());
        let mut order: Vec<_> = census.classes().iter().collect();
        order.sort_by_key(|(class, record)| (record.node.is_none(), record.node, **class));
        let count = u32::try_from(order.len()).unwrap_or(u32::MAX);
        let mut owners = FastMap::default();
        let mut owner_sectors = FastMap::default();
        for (index, (&class, record)) in order.into_iter().enumerate() {
            let (presentation, support) = record.owner;
            let rank = count.saturating_sub(u32::try_from(index).unwrap_or(u32::MAX));
            let t = usize::from(record.t);
            owners.insert(
                class,
                OwnerSlot {
                    presentation,
                    support,
                    t,
                    rank,
                },
            );
            if owner_sectors.insert(record.owner, class).is_some() {
                return Err(PError::MalformedLibrary(format!(
                    "two classes own sector {support:#x} of presentation {}",
                    presentation.0
                )));
            }
        }
        // memlow2: the memos by owner fate index (every non-zero sector).
        let routed = census.owner_count();
        let routes = (0..routed).map(|_| super::memo::Memo::new()).collect();
        let orbits = owners
            .keys()
            .map(|&class| (class, super::memo::Memo::new()))
            .collect();
        let route_orbits = (0..routed).map(|_| super::memo::Memo::new()).collect();
        let presentation_orbits = shapes.iter().map(|_| super::memo::Memo::new()).collect();
        let stage = staged.then(|| StageTables {
            cells: (0..routed).map(|_| OnceLock::new()).collect(),
            hereditary: owners
                .keys()
                .map(|&class| (class, OnceLock::new()))
                .collect(),
            coefficients: Default::default(),
        });
        Ok(Self {
            orbits,
            route_orbits,
            census,
            presentation_orbits,
            shapes,
            width: (max_arity + P_GAMMA_TAG_WIDTH).max(PTerminalCodec::KEY_SLOTS),
            terminals: library.terminals().len(),
            phases: PhasePlan { max_lines },
            owners,
            owner_sectors,
            routes,
            uid: super::step_memo::next_uid(),
            stage,
            arities: RwLock::default(),
        })
    }

    /// eng-stage: the cell of a routed sector (the index of its census fate),
    /// `None` on an owner sector, a zero sector or a census gap.
    fn routed_cell(&self, presentation: PresentationId, support: u64) -> Option<u32> {
        if self.owner_sectors.contains_key(&(presentation, support)) {
            return None;
        }
        self.census.index_of(presentation, support).flatten()
    }

    /// memlow2: the route memo of a non-zero sector (owner sectors included).
    fn route_cell(
        &self,
        presentation: PresentationId,
        support: u64,
    ) -> Option<&super::memo::Memo<Prepared>> {
        let index = self.census.index_of(presentation, support)??;
        self.routes.get(index as usize)
    }

    /// memlow2: the orbit memo of a routed sector (not an owner sector).
    fn route_orbit_cell(&self, presentation: PresentationId, support: u64) -> Option<&OrbitCell> {
        if self.owner_sectors.contains_key(&(presentation, support)) {
            return None;
        }
        let index = self.census.index_of(presentation, support)??;
        self.route_orbits.get(index as usize)
    }

    /// eng-stage: the routed sector of `cell`.
    fn stage_source(&self, cell: u32) -> Result<(PresentationId, u64), PError> {
        self.stage
            .as_ref()
            .and_then(|_| self.census.owner(cell))
            .map(|(sector, _, _)| sector)
            .ok_or_else(|| {
                PError::MalformedLibrary(format!(
                    "a staged Route key names the unknown cell {cell} (staged transport off?)"
                ))
            })
    }

    /// eng-stage: the coefficient behind a stage light handle's index.
    fn stage_coefficient(&self, index: u32) -> Option<Coefficient> {
        let stage = self.stage.as_ref()?;
        let table = stage
            .coefficients
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        table.0.get(index as usize).cloned()
    }

    /// eng-stage: the index of `coefficient` in the stage coefficient table.
    fn stage_coefficient_index(&self, coefficient: &Coefficient) -> Result<u32, PError> {
        let stage = self
            .stage
            .as_ref()
            .ok_or_else(|| PError::Contract("staged transport off".to_owned()))?;
        if let Some(&index) = stage
            .coefficients
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1
            .get(coefficient)
        {
            return Ok(index);
        }
        let mut table = stage
            .coefficients
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(&index) = table.1.get(coefficient) {
            return Ok(index);
        }
        let index = u32::try_from(table.0.len())
            .map_err(|_| PError::Contract("too many stage coefficients".to_owned()))?;
        table.0.push(coefficient.clone());
        table.1.insert(coefficient.clone(), index);
        Ok(index)
    }

    fn shape(&self, presentation: PresentationId) -> Result<&Shape, PError> {
        self.shapes.get(presentation.0 as usize).ok_or_else(|| {
            PError::MalformedLibrary(format!("unknown presentation {}", presentation.0))
        })
    }

    fn owner(&self, class: OwnerClassId) -> Result<&OwnerSlot, PError> {
        self.owners.get(&class).ok_or_else(|| {
            PError::MalformedLibrary(format!("unknown owner class {:016x}", class.0))
        })
    }

    /// The powers and tag slots of `view`, a key of `presentation`; the slots
    /// beyond the tag are zero in every key this library writes.
    fn split<'v>(
        &self,
        presentation: PresentationId,
        slots: &'v [i64],
    ) -> Result<(&'v [i64], &'v [i64]), PError> {
        let arity = self.shape(presentation)?.arity;
        if slots.len() != self.width || arity + P_GAMMA_TAG_WIDTH > self.width {
            return Err(PError::MalformedLibrary(format!(
                "a key of presentation {} has {} slots, not {}",
                presentation.0,
                slots.len(),
                self.width
            )));
        }
        let (powers, rest) = slots.split_at(arity);
        let (tag, padding) = rest.split_at(P_GAMMA_TAG_WIDTH);
        if padding.iter().any(|&slot| slot != 0) {
            return Err(PError::MalformedLibrary(format!(
                "a key of presentation {} has nonzero slots beyond its tag",
                presentation.0
            )));
        }
        Ok((powers, tag))
    }

    /// `powers ++ dense tag ++ zeros`; a tag outside the key range is
    /// [`PError::TagOutOfRange`].
    fn view(&self, powers: &[i64], tag: &GammaTag) -> Result<PView, PError> {
        let mut slots = ViewSlots::new();
        slots.extend(powers.iter().copied());
        tag.encode_dense_into(&mut slots)?;
        if slots.len() > self.width {
            return Err(PError::MalformedLibrary(format!(
                "a key of {} slots in a library of width {}",
                slots.len(),
                self.width
            )));
        }
        slots.resize(self.width, 0);
        Ok(PView::new(&slots))
    }

    fn padded(&self, mut slots: Vec<i64>) -> Result<IntegralKey, PError> {
        if slots.len() > self.width {
            return Err(PError::MalformedLibrary(format!(
                "a key of {} slots in a library of width {}",
                slots.len(),
                self.width
            )));
        }
        slots.resize(self.width, 0);
        IntegralKey::try_from_preallocated(slots)
            .map_err(|error| PError::MalformedLibrary(error.to_string()))
    }

    /// The terminal key of `terminal` with `tag`.
    fn terminal_key(&self, terminal: PTerminalId, tag: &GammaTag) -> Result<IntegralKey, PError> {
        self.padded(PTerminalCodec::encode(terminal, tag)?.into_powers())
    }

    /// The terminal and tag of a terminal key of the output. A key can come from
    /// a step record, so nothing of it is taken on trust: its slots beyond the
    /// codec's are zero and its terminal exists in this library.
    /// vk5l WP1: `limit` is the library's [`PLibrary::terminal_limit`]
    /// (its terminals, then keys retained by Retain requests).
    pub(crate) fn decode_terminal(
        &self,
        key: &IntegralKey,
        limit: usize,
    ) -> Result<(PTerminalId, GammaTag), PError> {
        let slots = key.powers();
        if slots.len() != self.width {
            return Err(PError::MalformedLibrary(format!(
                "a terminal key has {} slots, not {}",
                slots.len(),
                self.width
            )));
        }
        let (plain, padding) = slots.split_at(PTerminalCodec::KEY_SLOTS);
        if padding.iter().any(|&slot| slot != 0) {
            return Err(PError::MalformedLibrary(
                "a terminal key has nonzero slots beyond its tag".to_owned(),
            ));
        }
        let plain = IntegralKey::try_new(plain.iter().copied())
            .map_err(|error| PError::MalformedLibrary(error.to_string()))?;
        let (terminal, tag) = PTerminalCodec::decode(&plain)?;
        if terminal.0 as usize >= self.terminals.max(limit) {
            return Err(PError::MalformedLibrary(format!(
                "a terminal key names the unknown terminal {}",
                terminal.0
            )));
        }
        Ok((terminal, tag))
    }

    /// vk5l WP1: the owner of the sector of `powers` on `presentation` when
    /// the sector is an owner sector (not routed, not zero).
    pub(crate) fn direct_owner(
        &self,
        presentation: PresentationId,
        powers: &[i64],
    ) -> Option<OwnerClassId> {
        let shape = self.shapes.get(presentation.0 as usize)?;
        if powers.len() != shape.arity {
            return None;
        }
        let support = shape.support(powers);
        self.owner_sectors.get(&(presentation, support)).copied()
    }

    /// The owner of the sector of `powers` on `presentation`, routes followed;
    /// `None` for a zero sector.
    pub(crate) fn sector_owner(
        &self,
        library: &PLibrary,
        presentation: PresentationId,
        powers: &[i64],
    ) -> Result<Option<OwnerClassId>, PError> {
        let shape = self.shape(presentation)?;
        if powers.len() != shape.arity {
            return Err(PError::Unsupported(format!(
                "a key with {} powers on a presentation with {}",
                powers.len(),
                shape.arity
            )));
        }
        Ok(
            match self.sector(library, presentation, shape.support(powers))? {
                Sector::Zero => None,
                Sector::Owner(class) | Sector::Routed { class, .. } => Some(class),
            },
        )
    }

    /// The lines of a presentation.
    pub(crate) fn lines(&self, presentation: PresentationId) -> Result<u64, PError> {
        Ok(self.shape(presentation)?.lines)
    }

    /// The nonvanishing sectors of a presentation with the fewest lines. (A
    /// presentation has some thousand subsets of lines, the census millions of
    /// sectors.)
    pub(crate) fn smallest_sectors(
        &self,
        presentation: PresentationId,
    ) -> Result<Vec<u64>, PError> {
        let lines = self.shape(presentation)?.lines;
        let mut sectors: Vec<u64> = Vec::new();
        let mut support = lines;
        loop {
            let sector = (presentation, support);
            let fewer = sectors
                .first()
                .is_none_or(|known| support.count_ones() <= known.count_ones());
            let known = self.owner_sectors.contains_key(&sector)
                || matches!(self.census.index_of(sector.0, sector.1), Some(Some(_)));
            if fewer && known {
                if sectors
                    .first()
                    .is_some_and(|known| support.count_ones() < known.count_ones())
                {
                    sectors.clear();
                }
                sectors.push(support);
            }
            if support == 0 {
                return Ok(sectors);
            }
            support = (support - 1) & lines;
        }
    }

    /// The arities of the owners with a payload that reductions of keys with the
    /// lines `support` or fewer can reach: the owners of the sectors below, of the
    /// sectors below those owners' own, and of the ends of the edges of their
    /// lanes. Nodes that are not closed need no payload. A sector that the census
    /// does not have leads nowhere.
    pub(crate) fn needed_arities(
        &self,
        library: &PLibrary,
        presentation: PresentationId,
        support: u64,
    ) -> Result<Arc<BTreeSet<usize>>, PError> {
        let start = (presentation, support | self.shape(presentation)?.forced);
        if let Some(known) = self
            .arities
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&start)
        {
            return Ok(known.clone());
        }
        let mut arities = BTreeSet::new();
        let mut stack = vec![start];
        let mut seen: FastMap<(PresentationId, u64), ()> = FastMap::default();
        let mut classes = BTreeSet::new();
        while let Some(sector) = stack.pop() {
            if seen.insert(sector, ()).is_some() {
                continue;
            }
            let class = match (
                self.owner_sectors.get(&sector),
                self.census.fate(sector.0, sector.1),
            ) {
                (Some(class), _) => *class,
                (None, Some(CensusFate::Owner { class, .. })) => class,
                (None, _) => continue,
            };
            let (at, support) = sector;
            let removable = support & !self.shape(at)?.forced;
            for slot in (0..u64::BITS).filter(|slot| removable >> slot & 1 == 1) {
                stack.push((at, support & !(1 << slot)));
            }
            if !classes.insert(class) || library.open_node(class).is_some() {
                continue;
            }
            let (Ok(slot), Some(owner)) = (self.owner(class), library.owner(class)) else {
                continue;
            };
            stack.push((slot.presentation, slot.support));
            if owner.spec.payload.is_some() {
                arities.insert(self.shape(owner.spec.presentation)?.arity);
            }
            for &edge in &owner.spec.edge_maps {
                let Some(map) = library.edge_maps().get(edge) else {
                    continue;
                };
                let mut lines = self.shape(map.child)?.forced;
                for (line, child) in map.line_slots.iter().enumerate() {
                    if let Some(child) = child
                        && slot.support >> line & 1 == 1
                    {
                        lines |= 1 << child;
                    }
                }
                if let Some(merged) = map.merged_slot {
                    lines |= 1 << merged;
                }
                stack.push((map.child, lines));
            }
        }
        let arities = Arc::new(arities);
        self.arities
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(start, arities.clone());
        Ok(arities)
    }

    /// needs-compose: whether a key on the sector of `powers` on `presentation` survives [`TARGET_KEEP`].
    fn target_kept_sector(
        &self,
        library: &PLibrary,
        presentation: PresentationId,
        powers: &[i64],
    ) -> Result<bool, PError> {
        let Some(keep) = TARGET_KEEP.get() else {
            return Ok(true);
        };
        let support = self.shape(presentation)?.support(powers);
        Ok(match self.sector(library, presentation, support)? {
            Sector::Zero => true,
            Sector::Owner(class) | Sector::Routed { class, .. } => keep.contains(&class.0),
        })
    }

    /// The Route key of `powers` on `presentation` with `tag`.
    fn route_key(
        &self,
        presentation: PresentationId,
        powers: &[i64],
        tag: &GammaTag,
    ) -> Result<PKey, PError> {
        Ok(PKey::Route {
            presentation,
            view: self.view(powers, tag)?,
        })
    }

    /// The fate of a sector of `presentation`. A sector without a fate is a gap
    /// of the census, never a zero.
    fn sector<'e>(
        &'e self,
        _library: &PLibrary,
        presentation: PresentationId,
        support: u64,
    ) -> Result<Sector<'e>, PError> {
        let sector = (presentation, support);
        if let Some(&class) = self.owner_sectors.get(&sector) {
            return Ok(Sector::Owner(class));
        }
        match self.census.fate(presentation, support) {
            Some(CensusFate::Zero) => Ok(Sector::Zero),
            Some(CensusFate::Owner { class, map, .. }) => Ok(Sector::Routed { class, map }),
            None => Err(PError::MalformedLibrary(format!(
                "sector {support:#x} of presentation {} is not in the census",
                presentation.0
            ))),
        }
    }

    /// The weighted Route keys of `inputs`, checked one by one: a cancelled
    /// input is checked like every other.
    #[allow(clippy::mutable_key_type)] // PKey views cache their IntegralKey lazily; Hash/Ord read only the packed powers (rr-alloc)
    pub(crate) fn initial(
        &self,
        library: &PLibrary,
        inputs: Vec<(PresentationId, IntegralKey, Coefficient)>,
        limits: &ReductionLimits,
    ) -> Result<BTreeMap<PKey, Coefficient>, PError> {
        let context = library.coefficient_context();
        let one = GammaTag::one();
        let mut initial = BTreeMap::new();
        for (presentation, key, coefficient) in inputs {
            let shape = self.shapes.get(presentation.0 as usize).ok_or_else(|| {
                PError::Unsupported(format!(
                    "input on presentation {}, which this library does not have",
                    presentation.0
                ))
            })?;
            if key.powers().len() != shape.arity {
                return Err(PError::Unsupported(format!(
                    "an input of presentation {} has {} powers, not {}",
                    presentation.0,
                    key.powers().len(),
                    shape.arity
                )));
            }
            if !context.contains(&coefficient) {
                return Err(PError::ContextMismatch);
            }
            context
                .validate_with_limits(&coefficient, limits.exact_algebra)
                .map_err(algebra)?;
            let support = shape.support(key.powers());
            if support & !shape.lines != 0 {
                return Err(PError::Unsupported(format!(
                    "input {:?} of presentation {} has an ISP in its denominator",
                    key.powers(),
                    presentation.0
                )));
            }
            self.sector(library, presentation, support)?;
            if !self.target_kept_sector(library, presentation, key.powers())? {
                TARGET_PRUNED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                continue;
            }
            let key = self.route_key(presentation, key.powers(), &one)?;
            merge(context, limits, &mut initial, key, coefficient)?;
        }
        Ok(initial)
    }

    /// fwd-opt: the setup tasks a request on `inputs` may need, the most
    /// lines first: the owners and routed sectors of the presentations
    /// reachable from the inputs' presentations through the census routes
    /// (an over-approximation; a task no step needs only costs time on an
    /// otherwise idle worker), with orbit tasks only when keys are
    /// canonicalised.
    pub(crate) fn warm_tasks(
        &self,
        inputs: impl Iterator<Item = PresentationId>,
        canonical: bool,
        canonical_routes: bool,
    ) -> Vec<WarmTask> {
        let mut reached: std::collections::BTreeSet<PresentationId> = inputs.collect();
        loop {
            let before = reached.len();
            for index in 0..self.census.owner_count() as u32 {
                if let Some(((presentation, _), class, _)) = self.census.owner(index)
                    && reached.contains(&presentation)
                    && let Ok(slot) = self.owner(class)
                {
                    reached.insert(slot.presentation);
                }
            }
            if reached.len() == before {
                break;
            }
        }
        let mut tasks: Vec<(usize, WarmTask)> = Vec::new();
        for (&(presentation, _), &class) in &self.owner_sectors {
            if !reached.contains(&presentation) {
                continue;
            }
            let Ok(slot) = self.owner(class) else {
                continue;
            };
            tasks.push((slot.t, WarmTask::Program(class)));
            if canonical {
                tasks.push((slot.t, WarmTask::OwnerOrbit(class)));
            }
        }
        for index in 0..self.census.owner_count() as u32 {
            if let Some(((presentation, support), _, _)) = self.census.owner(index)
                && reached.contains(&presentation)
                && let Ok(shape) = self.shape(presentation)
            {
                tasks.push((
                    shape.line_count(support),
                    WarmTask::Route(presentation, support),
                ));
            }
        }
        if canonical_routes {
            for &presentation in &reached {
                if let Ok(shape) = self.shape(presentation) {
                    tasks.push((
                        shape.line_count(shape.lines),
                        WarmTask::PresentationOrbit(presentation),
                    ));
                }
            }
        }
        // The most lines first (the order the phases need them), then a fixed
        // order (hash-map iteration order is not one).
        tasks.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let top = tasks.first().map_or(0, |task| task.0);
        let floor = top.saturating_sub(warm_levels());
        tasks.retain(|task| task.0 >= floor);
        tasks.truncate(warm_max());
        tasks.into_iter().map(|(_, task)| task).collect()
    }

    /// Run one request; the terminal keys of the output are [`PTerminalCodec`]
    /// keys. vk5l WP2: every stepped (or replayed) key of a boxed node
    /// outside its certified set is added to `outside`.
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::mutable_key_type)] // PKey views cache their IntegralKey lazily; Hash/Ord read only the packed powers (rr-alloc)
    pub(crate) fn run_reporting(
        &self,
        library: &PLibrary,
        initial: BTreeMap<PKey, Coefficient>,
        arithmetic: OrderedWeightArithmetic,
        scheduler: OrderedSchedulerOptions,
        cache: Option<&OrderedStepCache>,
        limits: ReductionLimits,
        mut inspector: Option<&mut dyn PInspector>,
        retain: bool,
        outside: &mut BTreeSet<super::library::POutsideKey>,
        tadic: Option<Option<u8>>,
        tadic_variants: Option<crate::reduction::TadicVariants>,
    ) -> Result<OrderedOutput, PError> {
        // p requests run the p profile (M5 batch 2) unless the caller chose one.
        let scheduler = scheduler.resolve_profile(OrderedProfile::P);
        let census = match inspector.as_deref_mut().and_then(PInspector::path_census) {
            Some(census) => PCensusMode {
                on: true,
                keep_apply_keys: census.options.keep_apply_keys,
            },
            None => PCensusMode::OFF,
        };
        let counted = super::step_memo::begin(scheduler.threads);
        // The same process-wide snapshot appends the pruning marker to the
        // library's step identity, so persistent pruned/unpruned records cannot
        // be attached or reopened across modes.
        let zero_pruning = super::library::prune_zero_children_enabled()
            .then(|| ZeroPruningCounters::new(super::library::prune_zero_children_reported()));
        if let Some(refusal) = library.orbit_requirement_refusal() {
            return Err(refusal);
        }
        let canonical = library.orbit_canonicalization();
        let canonical_routes = canonical && library.route_canonicalization();
        // fwd-opt: setup tasks for the workers of a multi-thread request.
        let warm: Vec<WarmTask> = if scheduler.threads > 1 {
            self.warm_tasks(
                initial.keys().filter_map(|key| match key {
                    PKey::Route { presentation, .. } => Some(*presentation),
                    PKey::Apply { class, .. } => {
                        self.owner(*class).ok().map(|slot| slot.presentation)
                    }
                    PKey::Stage { .. } => None,
                }),
                canonical,
                canonical_routes,
            )
        } else {
            Vec::new()
        };
        let mut kernel = PKernel {
            stepper: PStepper {
                library,
                engine: self,
                limits,
                census,
                canonical: library.orbit_canonicalization(),
                canonical_routes: library.orbit_canonicalization()
                    && library.route_canonicalization(),
                prefer_high: library.orbit_prefer_high(),
                zero_pruning: zero_pruning.as_ref(),
                warm: &warm,
                staged: self.stage.is_some()
                    && !census.on
                    && !crate::reduction::ordered_reduction::p_requests_run_the_adjoint_tail(),
                counted,
                retain,
            },
            inspector,
            outside: BTreeSet::new(),
            tadic,
            tadic_variants,
            phase_stats: stage_stats::enabled().then(PhaseStats::default),
            active: library
                .program_budget()
                .map(super::payload_cache::PProgramBudget::enter_request),
            forward_end_release: ends_with_forward_release(&arithmetic),
            owner_mark: OwnerMark::default(),
            owner_releases: OwnerReleases::default(),
        };
        let output = run_with_step_cache_and_options(
            &mut kernel,
            &mut ReductionRequest::default(),
            initial,
            Vec::new(),
            arithmetic,
            scheduler,
            cache,
        );
        // rr-alloc diagnostics: the step memo counters of this thread (all
        // steps at one thread).
        if let Ok(path) = std::env::var("RUSTRED_P_STEP_MEMO_STATS") {
            use std::io::Write;
            let [ih, im, ie, rh, rm, re, distinct] = super::step_memo::report_counters();
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(
                    file,
                    "{{\"insertion\":{{\"hits\":{ih},\"misses\":{im},\"entries\":{ie}}},\"route\":{{\"hits\":{rh},\"misses\":{rm},\"entries\":{re}}},\"coefficients\":{distinct}}}"
                );
            }
        }
        if let Some(counters) = zero_pruning
            .as_ref()
            .filter(|_| super::library::prune_zero_children_reported())
        {
            eprintln!(
                "rustred.p-zero-pruning.v1 canonical_candidates_before_parent_merge={} known_zero_candidates_pruned={} complete={}",
                counters.canonical_candidates.load(AtomicOrdering::Relaxed),
                counters.known_zero.load(AtomicOrdering::Relaxed),
                output.is_ok(),
            );
        }
        // memlow1: false when the forward pass already stopped using the
        // shared memo (`forward_finished`).
        super::step_memo::end(kernel.stepper.counted);
        canon_stats::flush();
        outside.append(&mut kernel.outside);
        output
    }
}

#[cfg(test)]
thread_local! {
    /// memlow1 review tests: (hook, whether the request still counts on the
    /// shared step memo after it) for every forward-end hook of the p kernel
    /// run on this thread.
    static FORWARD_LOG: std::cell::RefCell<Vec<(&'static str, bool)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// fwd-opt: light steps (worker threads of a layered request only, switched
/// on per thread by `OrderedStepper::set_light`): a memoised route step hands
/// its singly met children over as (key, handle) pairs, handle = shared memo
/// coefficient index and sign, beside the materialised terms; the caller
/// takes them right after the step (`take_light`) and maps a handle to a
/// value only once per request (`light_value`). `RUSTRED_P_LIGHT_STEPS=off`
/// disables it. Value-neutral (the same terms, the same coefficients).
/// `RUSTRED_P_RAW_ZERO=0|off|false` disables zero pruning on the raw sector
/// of a routed child ([`PStepper::raw_known_zero`]); default on.
fn raw_zero_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("RUSTRED_P_RAW_ZERO").as_deref(),
            Ok("0" | "off" | "false")
        )
    })
}

pub(crate) mod light {
    use std::cell::{Cell, RefCell};
    use std::sync::OnceLock;

    use super::PKey;

    thread_local! {
        static ON: Cell<bool> = const { Cell::new(false) };
        static OUT: RefCell<Vec<(PKey, u64)>> = const { RefCell::new(Vec::new()) };
    }

    fn allowed() -> bool {
        static ALLOWED: OnceLock<bool> = OnceLock::new();
        *ALLOWED.get_or_init(|| {
            !matches!(
                std::env::var("RUSTRED_P_LIGHT_STEPS").as_deref(),
                Ok("0" | "off" | "false")
            )
        })
    }

    pub(crate) fn set(on: bool) {
        ON.with(|cell| cell.set(on && allowed()));
    }

    pub(crate) fn enabled() -> bool {
        ON.with(Cell::get)
    }

    /// A handle: shared or this thread's (`local`) memo index, and sign.
    /// A local handle is valid only on the thread that made it, and only for
    /// the generation of its memo state (bits 40-55; 0 without a cache
    /// budget, lane bytebound).
    pub(crate) fn handle(index: u32, negative: bool, local: bool) -> u64 {
        let generation = if local {
            u64::from(super::super::step_memo::generation()) << 40
        } else {
            0
        };
        (1 << 63)
            | (u64::from(negative) << 62)
            | (u64::from(local) << 61)
            | generation
            | u64::from(index)
    }

    /// The memo generation of a local handle.
    pub(crate) fn generation(handle: u64) -> u16 {
        (handle >> 40) as u16
    }

    pub(crate) fn split(handle: u64) -> (u32, bool) {
        ((handle & 0xFFFF_FFFF) as u32, handle >> 62 & 1 == 1)
    }

    pub(crate) fn is_local(handle: u64) -> bool {
        handle >> 61 & 1 == 1
    }

    /// Tag of a handle of the engine's stage coefficient table. Bits of a
    /// light handle: 63 set, 62 the sign, 61 local, 60 the step cache's own
    /// handles, 59 this tag, 40-55 the memo generation of a local handle,
    /// 0-31 the index. The step cache reads a handle BEFORE the engine does
    /// and takes everything with its tag for its own, so this tag must stay
    /// clear of it (a shared bit gave another child's coefficient).
    const STAGE: u64 = 1 << 59;
    const _: () = assert!(
        STAGE & crate::reduction::ordered_reduction::step_cache::kernel::CACHE_HANDLE == 0
            && STAGE & (0xFFFF << 40 | 0xFFFF_FFFF) == 0
    );

    /// eng-stage: a handle of the engine's stage coefficient table (never
    /// local: valid for the engine's life).
    pub(crate) fn stage(index: u32, negative: bool) -> u64 {
        (1 << 63) | (u64::from(negative) << 62) | STAGE | u64::from(index)
    }

    pub(crate) fn is_stage(handle: u64) -> bool {
        handle & STAGE != 0
    }

    pub(super) fn put(children: Vec<(PKey, u64)>) {
        OUT.with(|out| *out.borrow_mut() = children);
    }

    pub(crate) fn clear() {
        OUT.with(|out| out.borrow_mut().clear());
    }

    pub(crate) fn take() -> Vec<(PKey, u64)> {
        OUT.with(|out| std::mem::take(&mut *out.borrow_mut()))
    }

    /// Light children of an Insertion step before canonicalisation: the
    /// child presentation, the absolute tag and (powers, handle) pairs.
    pub(crate) type Pending = (super::PresentationId, super::GammaTag, Vec<(Vec<i64>, u64)>);

    thread_local! {
        static PENDING: RefCell<Option<Pending>> = const { RefCell::new(None) };
    }

    /// fwd-opt: an Insertion step hands its memoised children over by handle.
    pub(crate) fn put_pending(pending: Pending) {
        PENDING.with(|cell| *cell.borrow_mut() = Some(pending));
    }

    pub(super) fn take_pending() -> Option<Pending> {
        PENDING.with(|cell| cell.borrow_mut().take())
    }

    /// The handle with its sign flipped.
    pub(crate) fn flip(handle: u64) -> u64 {
        handle ^ (1 << 62)
    }
}

/// fwd-opt: a per-thread, direct-mapped cache of canonical images. The
/// image of a key under its automorphisms (and the sign) is a pure function
/// of the engine, the presentation or owner class, the orientation and the
/// powers; a key reached from many parents (14 contributions per key on
/// NO3 L4_d2_r8) is canonicalised once per cache residency instead of once per
/// contribution. `RUSTRED_P_CANON_CACHE=off` disables it,
/// `RUSTRED_P_CANON_CACHE=<b>` sets 2^b entries per thread (default 2^13).
/// Errors are not cached (computed again). Value-neutral.
/// `RUSTRED_P_ORBIT_ACROSS=on`: the presentation-wide step of Route
/// canonicalisation may move a key onto another subsector (orbit
/// canonicalisation before orbitsw). Default off: images stay in the key's sector.
pub(crate) fn orbit_across_sectors() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("RUSTRED_P_ORBIT_ACROSS")
                .as_deref()
                .map(str::trim),
            Ok("1" | "on" | "yes" | "true")
        )
    })
}

/// Orbit canonicalisation counters and the moved-key dump.
///
/// Counters (process-wide): keys whose image was computed (cache misses) and
/// keys moved, for Apply and Route keys; [`canon_counts::report`] prints them.
/// `RUSTRED_P_CANON_DUMP=<file>`: one line per computed move,
/// `apply|route <TAB> owner class|presentation <TAB> key <TAB> image <TAB> sign`
/// (a key evicted from the canonicalisation cache and met again is written
/// again).
/// eng-stage: counters of the staged route transport (process totals; one
/// relaxed add per staged step, nothing on today's path) and the opt-in
/// `RUSTRED_P_PHASE_STATS=1` (either mode): one stderr line per phase end and
/// one every 2^20 popped keys with the scheduler's own counters, and at the
/// end of each forward pass the process totals of the orbit canonicalisation.
pub(crate) mod stage_stats {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Route steps that took the stages.
    pub(crate) static ROUTES: AtomicU64 = AtomicU64::new(0);
    /// Steps of Stage keys.
    pub(crate) static STEPS: AtomicU64 = AtomicU64::new(0);
    /// Children of staged steps (the first stage of a Route key included),
    /// after the zero filters.
    pub(crate) static TERMS: AtomicU64 = AtomicU64::new(0);
    /// Intermediates dropped as hereditarily zero.
    pub(crate) static PRUNED: AtomicU64 = AtomicU64::new(0);

    pub(crate) fn add(counter: &AtomicU64, n: usize) {
        counter.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// `[routes, steps, terms, pruned]`.
    pub(crate) fn snapshot() -> [u64; 4] {
        [&ROUTES, &STEPS, &TERMS, &PRUNED].map(|c| c.load(Ordering::Relaxed))
    }

    pub(crate) fn enabled() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var("RUSTRED_P_PHASE_STATS").as_deref() == Ok("1"))
    }
}

/// eng-stage: the state of `RUSTRED_P_PHASE_STATS` lines of one request.
#[derive(Default)]
struct PhaseStats {
    started: Option<std::time::Instant>,
    phase: usize,
    processed: usize,
    emitted: usize,
    merged: usize,
    cancelled: usize,
    staged: [u64; 4],
    printed: usize,
}

impl PhaseStats {
    fn start(&mut self, phase: usize, progress: &CandidateOrderedReductionProgress) {
        *self = Self {
            started: Some(std::time::Instant::now()),
            phase,
            processed: progress.processed_keys,
            emitted: progress.emitted_terms,
            merged: progress.merged_terms,
            cancelled: progress.cancelled_terms,
            staged: stage_stats::snapshot(),
            printed: usize::MAX,
        };
    }

    /// One line: `what` (`end` or `in`), the deltas since the phase start.
    fn line(
        &self,
        what: &str,
        progress: &CandidateOrderedReductionProgress,
        support: Option<usize>,
    ) {
        let now = stage_stats::snapshot();
        let delta = |i: usize| now[i] - self.staged[i];
        let processed = progress.processed_keys - self.processed;
        eprintln!(
            "rustred phase-stats: {what} phase {} {} t={} s={:.1} processed={} route_keys={} stage_steps={} emitted={} \
             stage_terms={} pruned={} staged_routes={} merged={} cancelled={} frontier={} peak_frontier={} rss_gb={:.2}",
            self.phase,
            if self.phase.is_multiple_of(2) {
                "route"
            } else {
                "apply"
            },
            support.map_or(-1, |t| t as i64),
            self.started.map_or(0.0, |t| t.elapsed().as_secs_f64()),
            processed,
            processed as u64 - delta(1),
            delta(1),
            progress.emitted_terms - self.emitted,
            delta(2),
            delta(3),
            delta(0),
            progress.merged_terms - self.merged,
            progress.cancelled_terms - self.cancelled,
            progress.frontier_keys,
            progress.peak_frontier_keys,
            crate::reduction::ordered_reduction::memstats::rss_bytes() as f64 / 1e9,
        );
        // compact-poly-land: the prepared coefficient parts by stored form (`RUSTRED_P_COMPACT_CENSUS=1`)
        if crate::algebra::indexed::compact::census::enabled() {
            eprintln!("{}", crate::algebra::indexed::compact::census::line());
        }
    }
}

pub(crate) mod canon_counts {
    use std::io::Write;
    use std::sync::Mutex;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COMPUTED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
    static MOVED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

    fn dump() -> Option<&'static Mutex<std::io::BufWriter<std::fs::File>>> {
        static DUMP: OnceLock<Option<Mutex<std::io::BufWriter<std::fs::File>>>> = OnceLock::new();
        DUMP.get_or_init(|| {
            let path = std::env::var_os("RUSTRED_P_CANON_DUMP")?;
            match std::fs::File::create(&path) {
                Ok(file) => Some(Mutex::new(std::io::BufWriter::new(file))),
                Err(error) => {
                    eprintln!(
                        "rustred: RUSTRED_P_CANON_DUMP {}: {error}",
                        path.to_string_lossy()
                    );
                    None
                }
            }
        })
        .as_ref()
    }

    /// One computed canonicalisation (`route`: a Route key, else Apply).
    pub(crate) fn computed<I: AsRef<[i64]>>(
        route: bool,
        moved: Option<&(I, bool)>,
        line: impl FnOnce() -> String,
    ) {
        let at = usize::from(route);
        COMPUTED[at].fetch_add(1, Ordering::Relaxed);
        let Some((image, negative)) = moved else {
            return;
        };
        MOVED[at].fetch_add(1, Ordering::Relaxed);
        if let Some(dump) = dump()
            && let Ok(mut out) = dump.lock()
        {
            let _ = writeln!(
                out,
                "{}\t{:?}\t{}",
                line(),
                image.as_ref(),
                if *negative { "-" } else { "+" }
            );
        }
    }

    /// `(apply computed, apply moved, route computed, route moved)`; flushes
    /// the dump.
    pub(crate) fn report() -> (u64, u64, u64, u64) {
        if let Some(dump) = dump()
            && let Ok(mut out) = dump.lock()
        {
            let _ = out.flush();
        }
        (
            COMPUTED[0].load(Ordering::Relaxed),
            MOVED[0].load(Ordering::Relaxed),
            COMPUTED[1].load(Ordering::Relaxed),
            MOVED[1].load(Ordering::Relaxed),
        )
    }
}

pub(crate) mod canon_cache {
    use std::cell::RefCell;
    use std::sync::OnceLock;

    use smallvec::SmallVec;

    use super::PError;

    pub(super) type Powers = SmallVec<[i64; 16]>;

    struct Entry {
        id: u64,
        powers: Powers,
        image: Option<(Powers, bool)>,
    }

    #[derive(Default)]
    struct Cache {
        engine: u64,
        flags: u8,
        entries: Vec<Option<Entry>>,
    }

    thread_local! {
        static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
    }

    /// helper-vh2 B3: (slots, filled) of this thread's cache.
    pub(crate) fn occupancy() -> (usize, usize) {
        CACHE.with(|cache| {
            let cache = cache.borrow();
            (
                cache.entries.len(),
                cache.entries.iter().filter(|e| e.is_some()).count(),
            )
        })
    }

    /// helper-vh2 B3: drop this thread's cache.
    pub(crate) fn release() {
        CACHE.with(|cache| cache.borrow_mut().entries = Vec::new());
    }

    /// The cache size of this thread: `RUSTRED_P_CANON_CACHE` when set;
    /// unset, 2^13 entries on the thread of a one-thread request and none on
    /// the workers of a multi-thread request (measured at 16 threads on NO3
    /// L4_d2_r8, batch 5: no instruction saved, +60 MB of caches; a worker
    /// sees about 1/16 of the keys).
    pub(super) fn bits() -> Option<u32> {
        static BITS: OnceLock<Option<Option<u32>>> = OnceLock::new();
        let set = *BITS.get_or_init(|| match std::env::var("RUSTRED_P_CANON_CACHE").as_deref() {
            Ok("0" | "off" | "false") => Some(None),
            Ok(value) => Some(
                value
                    .parse::<u32>()
                    .ok()
                    .filter(|b| (4..=24).contains(b))
                    .or(Some(13)),
            ),
            Err(_) => None,
        });
        match set {
            Some(bits) => bits,
            None => super::super::step_memo::single_thread().then_some(13),
        }
    }

    #[inline]
    fn hash(id: u64, powers: &[i64]) -> u64 {
        let mut h = id.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        for &power in powers {
            h = (h.rotate_left(5) ^ power as u64).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
        h ^ (h >> 31)
    }

    /// The canonical image of `powers` under `id` (a presentation, or an owner
    /// class with the top bit set), from the cache or `compute`.
    pub(super) fn lookup(
        engine: u64,
        id: u64,
        flags: u8,
        powers: &[i64],
        compute: impl FnOnce() -> Result<Option<(Vec<i64>, bool)>, PError>,
    ) -> Result<Option<(Powers, bool)>, PError> {
        let Some(bits) = bits() else {
            return Ok(compute()?.map(|(image, negative)| (Powers::from_vec(image), negative)));
        };
        let at = (hash(id, powers) >> (64 - bits)) as usize;
        let found = CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.engine != engine || cache.flags != flags || cache.entries.is_empty() {
                cache.engine = engine;
                cache.flags = flags;
                cache.entries.clear();
                cache.entries.resize_with(1 << bits, || None);
            }
            match &cache.entries[at] {
                Some(entry) if entry.id == id && entry.powers.as_slice() == powers => Some(
                    entry
                        .image
                        .as_ref()
                        .map(|(image, negative)| (image.clone(), *negative)),
                ),
                _ => None,
            }
        });
        if let Some(image) = found {
            return Ok(image);
        }
        let image = compute()?.map(|(image, negative)| (Powers::from_vec(image), negative));
        CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.engine == engine && cache.flags == flags && at < cache.entries.len() {
                cache.entries[at] = Some(Entry {
                    id,
                    powers: Powers::from_slice(powers),
                    image: image.clone(),
                });
            }
        });
        Ok(image)
    }
}

/// fwd-opt: a per-thread, direct-mapped cache of Apply key priorities (the
/// owner's order key: a pure function of the engine, the class and the
/// packed key). A key reached from many parents has its position computed
/// once per cache residency. Same switch as [`canon_cache`]
/// (`RUSTRED_P_CANON_CACHE`). Errors are not cached. Value-neutral.
pub(crate) mod order_cache {
    use std::cell::RefCell;
    use std::hash::BuildHasher;

    use super::{EngineHash, PError, PPriority};
    use crate::reduction::ordered_reduction::CompactPowers;

    struct Entry {
        class: u64,
        packed: CompactPowers,
        priority: PPriority,
    }

    #[derive(Default)]
    struct Cache {
        engine: u64,
        entries: Vec<Option<Entry>>,
    }

    thread_local! {
        static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
    }

    /// helper-vh2 B3: (slots, filled) of this thread's cache.
    pub(crate) fn occupancy() -> (usize, usize) {
        CACHE.with(|cache| {
            let cache = cache.borrow();
            (
                cache.entries.len(),
                cache.entries.iter().filter(|e| e.is_some()).count(),
            )
        })
    }

    /// helper-vh2 B3: drop this thread's cache.
    pub(crate) fn release() {
        CACHE.with(|cache| cache.borrow_mut().entries = Vec::new());
    }

    pub(super) fn lookup(
        engine: u64,
        class: u64,
        packed: &CompactPowers,
        compute: impl FnOnce() -> Result<PPriority, PError>,
    ) -> Result<PPriority, PError> {
        let Some(bits) = super::canon_cache::bits() else {
            return compute();
        };
        let hash = EngineHash.hash_one((class, packed));
        let at = (hash >> (64 - bits)) as usize;
        let found = CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.engine != engine || cache.entries.is_empty() {
                cache.engine = engine;
                cache.entries.clear();
                cache.entries.resize_with(1 << bits, || None);
            }
            match &cache.entries[at] {
                Some(entry) if entry.class == class && entry.packed == *packed => {
                    Some(entry.priority.clone())
                }
                _ => None,
            }
        });
        if let Some(priority) = found {
            return Ok(priority);
        }
        let priority = compute()?;
        CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.engine == engine && at < cache.entries.len() {
                cache.entries[at] = Some(Entry {
                    class,
                    packed: packed.clone(),
                    priority: priority.clone(),
                });
            }
        });
        Ok(priority)
    }
}

/// fwd-opt diagnostics: canonicalisation coverage of the stepped Apply keys
/// per owner class (`RUSTRED_P_CANON_STATS=<file>`, one JSON line per class
/// at the end of each request). Per class: keys, keys whose owner has a
/// nontrivial group, keys on which every action is exact (signed slot
/// permutation on the key: canonicalised), keys on which no action is exact
/// (escape canonicalisation entirely), keys with at least one inexact action
/// (an ISP with a nonzero power maps to a combination), keys whose line part
/// some inexact action would lower (candidate duplicates by symmetry), and
/// the number of actions.
pub(crate) mod canon_stats {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock};

    static PATH: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    static STATS: Mutex<BTreeMap<u64, [u64; 7]>> = Mutex::new(BTreeMap::new());

    pub(crate) fn enabled() -> bool {
        PATH.get_or_init(|| std::env::var_os("RUSTRED_P_CANON_STATS").map(Into::into))
            .is_some()
    }

    pub(crate) fn record(class: u64, actions: u64, exact: u64, inexact: u64, better: bool) {
        let mut stats = STATS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = stats.entry(class).or_default();
        entry[0] += 1;
        entry[1] += u64::from(actions > 0);
        entry[2] += u64::from(actions > 0 && inexact == 0);
        entry[3] += u64::from(actions > 0 && exact == 0);
        entry[4] += u64::from(inexact > 0);
        entry[5] += u64::from(better);
        entry[6] = actions;
    }

    pub(crate) fn flush() {
        use std::io::Write;
        let Some(Some(path)) = PATH.get() else {
            return;
        };
        let stats = std::mem::take(
            &mut *STATS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            for (
                class,
                [
                    keys,
                    nontrivial,
                    all_exact,
                    none_exact,
                    some_inexact,
                    better,
                    actions,
                ],
            ) in stats
            {
                let _ = writeln!(
                    file,
                    "{{\"class\":\"{class:016x}\",\"keys\":{keys},\"nontrivial\":{nontrivial},\"all_exact\":{all_exact},\"none_exact\":{none_exact},\"some_inexact\":{some_inexact},\"line_lowered\":{better},\"actions\":{actions}}}"
                );
            }
        }
    }
}

fn algebra(error: ExactAlgebraError) -> PError {
    ReductionError::ExactAlgebra(error).into()
}

/// Add `coefficient` to `key`; a sum that cancels leaves no entry.
pub(super) fn merge<K: Ord>(
    context: &CoefficientContext,
    limits: &ReductionLimits,
    terms: &mut BTreeMap<K, Coefficient>,
    key: K,
    coefficient: Coefficient,
) -> Result<(), PError> {
    use std::collections::btree_map::Entry;
    crate::prof_fine!(StepMerge);
    if coefficient.is_zero() {
        return Ok(());
    }
    match terms.entry(key) {
        Entry::Vacant(entry) => {
            entry.insert(coefficient);
        }
        Entry::Occupied(mut entry) => {
            let sum = crate::prof_wrap!(
                StepAdd,
                context.try_add(entry.get(), &coefficient, limits.exact_algebra)
            )
            .map_err(algebra)?;
            if sum.is_zero() {
                entry.remove();
            } else {
                entry.insert(sum);
            }
        }
    }
    Ok(())
}

/// fwd-opt: the step-local merge of a whole child list at once: the same
/// map as `merge` applied pair by pair (exact sums are canonical; a key whose
/// sum is zero is absent), built by one sort and a bulk insert instead of a
/// B-tree insertion per child.
pub(super) fn merge_all<K: Ord>(
    context: &CoefficientContext,
    limits: &ReductionLimits,
    mut pairs: Vec<(K, Coefficient)>,
) -> Result<StepTerms<K>, PError> {
    // `RUSTRED_P_SORTED_MERGE=off`: the pair-by-pair B-tree merge (control);
    // `=map`: the sorted merge collected into a B-tree (control of the
    // vector); default: the sorted merge kept as the step's vector.
    if terms_form() == TermsForm::Pairs {
        let mut terms = BTreeMap::new();
        for (key, coefficient) in pairs {
            merge(context, limits, &mut terms, key, coefficient)?;
        }
        return Ok(StepTerms::Map(terms));
    }
    pairs.retain(|(_, coefficient)| !coefficient.is_zero());
    // Stable: equal keys keep their emission order (the order of the sums).
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut merged: Vec<(K, Coefficient)> = Vec::with_capacity(pairs.len());
    let mut zeros = false;
    for (key, coefficient) in pairs {
        match merged.last_mut() {
            Some((last, sum)) if (*last).cmp(&key) == std::cmp::Ordering::Equal => {
                *sum = context
                    .try_add(sum, &coefficient, limits.exact_algebra)
                    .map_err(algebra)?;
                zeros |= sum.is_zero();
            }
            _ => merged.push((key, coefficient)),
        }
    }
    if zeros {
        merged.retain(|(_, coefficient)| !coefficient.is_zero());
    }
    Ok(StepTerms::from_sorted_unique(merged))
}

/// [`merge`] into a step's children (either form).
pub(super) fn merge_terms<K: Ord>(
    context: &CoefficientContext,
    limits: &ReductionLimits,
    terms: &mut StepTerms<K>,
    key: K,
    coefficient: Coefficient,
) -> Result<(), PError> {
    crate::prof_fine!(StepMerge);
    terms.merge_with(key, coefficient, |left, right| {
        crate::prof_wrap!(StepAdd, context.try_add(left, right, limits.exact_algebra)).map_err(algebra)
    })
}

/// The route of a sector as an exact, verified transport.
fn compile_route(
    source: &Presentation,
    target: &Presentation,
    map: &SignedAffineLoopMap,
    source_support: u64,
    target_support: u64,
) -> Result<Prepared, PError> {
    let verified = verify_route(source, target, map, source_support)?;
    transport_of(source, target, verified, source_support, target_support)
}

/// The route of a sector from its saved verification (p artefact v2, spec
/// item 4): a trusted restore ([`symmetry::saved::SavedVerifiedMap::restore`])
/// of the map that [`verify_route`] proved when the package was written, then
/// the same transport compilation. `None` without a saved record or when the
/// record does not restore (the caller then verifies, as without saved routes).
fn restored_route(
    library: &PLibrary,
    source: &Presentation,
    target: &Presentation,
    map: &SignedAffineLoopMap,
    source_support: u64,
    target_support: u64,
) -> Option<Result<Prepared, PError>> {
    let verified =
        library
            .saved_routes()?
            .restore(source, target, source_support, target_support, map)?;
    Some(transport_of(
        source,
        target,
        verified,
        source_support,
        target_support,
    ))
}

pub(crate) fn transport_of(
    source: &Presentation,
    target: &Presentation,
    verified: symmetry::VerifiedMap,
    source_support: u64,
    target_support: u64,
) -> Result<Prepared, PError> {
    let root = |presentation: &Presentation, support: u64| {
        Mask::try_new((0..presentation.slots.len()).map(|slot| support >> slot & 1 == 1))
            .map_err(|error| PError::MalformedLibrary(error.to_string()))
    };
    Ok(integral_transport::compile(
        &source.family,
        Arc::clone(&target.family),
        Arc::new(verified),
        root(source, source_support)?,
        root(target, target_support)?,
        ExpansionLimits::default(),
    )?)
}

/// The exact verification of the route map of a sector.
pub(crate) fn verify_route(
    source: &Presentation,
    target: &Presentation,
    map: &SignedAffineLoopMap,
    source_support: u64,
) -> Result<symmetry::VerifiedMap, PError> {
    let context = source.family.coefficient_context();
    let (loops_in, loops_out) = (usize::from(map.loops_in), usize::from(map.loops_out));
    // A Symbolica resource limit (a cancelled request, an elapsed or RSS
    // budget) stays a resource error, which the route memo does not keep.
    let malformed = |error: symmetry::Error| match crate::reduction::resource_limit_error(&error) {
        Some(limit) => PError::Engine(ReductionError::Resources(limit.clone())),
        None => PError::MalformedLibrary(format!(
            "the route of sector {source_support:#x} of presentation {}: {error}",
            source.id.0
        )),
    };
    let matrix = |rows, columns, values: &[i64]| {
        CoefficientMatrix::try_new(
            rows,
            columns,
            values.iter().map(|&value| context.integer(value)),
        )
        .map_err(malformed)
    };
    let momentum = MomentumMap::new(
        matrix(loops_in, loops_out, &map.loop_linear)?,
        matrix(loops_in, 1, &map.loop_external)?,
        matrix(1, 1, &[i64::from(map.external_sign)])?,
    );
    let verified = symmetry::verify(
        &source.family,
        &target.family,
        momentum,
        symmetry::Limits::default(),
    )
    .map_err(malformed)?;
    Ok(verified)
}

/// Every routed sector of `library` (census fate `Owner` on a sector that is
/// not an owner sector), in census order, with its owner's presentation and
/// support and its census map.
pub(crate) fn routed_sectors(
    library: &PLibrary,
) -> Vec<(
    PresentationId,
    u64,
    PresentationId,
    u64,
    &SignedAffineLoopMap,
)> {
    let census = library.census_compact();
    let owners: BTreeMap<OwnerClassId, (PresentationId, u64)> = census
        .classes()
        .iter()
        .map(|(class, record)| (*class, record.owner))
        .collect();
    let owner_sectors: std::collections::BTreeSet<(PresentationId, u64)> =
        owners.values().copied().collect();
    (0..census.owner_count() as u32)
        .filter_map(|index| {
            let ((presentation, support), class, map) = census.owner(index)?;
            if owner_sectors.contains(&(presentation, support)) {
                return None;
            }
            let &(target, target_support) = owners.get(&class)?;
            Some((presentation, support, target, target_support, map))
        })
        .collect()
}

/// The shared, read-only part of the adapter: pure positions and steps.
#[derive(Debug)]
struct ZeroPruningCounters {
    // These are canonical candidates BEFORE per-parent merging, not the
    // coalesced emitted children counted by PCensusAgg::ch_zero.
    canonical_candidates: AtomicU64,
    known_zero: AtomicU64,
    /// Whether to count at all: only when the counters are reported
    /// (`RUSTRED_P_PRUNE_ZERO_CHILDREN=1`, their only reader). The two
    /// atomics are shared by every worker of the request, and an add per
    /// child moved their cache line between cores at every step (19.6 % of
    /// the workers' CPU on a 4e9-op walk at 32 threads).
    counting: bool,
}

impl Default for ZeroPruningCounters {
    /// Counting (the unit tests read the counters).
    fn default() -> Self {
        Self::new(true)
    }
}

impl ZeroPruningCounters {
    fn new(counting: bool) -> Self {
        Self {
            canonical_candidates: AtomicU64::new(0),
            known_zero: AtomicU64::new(0),
            counting,
        }
    }

    /// One canonical candidate (`zero`: pruned as known zero).
    fn candidate(&self, zero: bool) {
        if self.counting {
            self.canonical_candidates
                .fetch_add(1, AtomicOrdering::Relaxed);
            if zero {
                self.known_zero.fetch_add(1, AtomicOrdering::Relaxed);
            }
        }
    }
}

/// The shared, read-only part of the adapter: pure positions and steps.
#[derive(Clone, Copy)]
pub(crate) struct PStepper<'l> {
    library: &'l PLibrary,
    engine: &'l PEngine,
    limits: ReductionLimits,
    census: PCensusMode,
    /// Orbit canonicalisation of Apply keys ([`PLibrary::orbit_canonicalization`]).
    canonical: bool,
    /// And of the Route keys of routed sectors ([`PLibrary::route_canonicalization`]).
    canonical_routes: bool,
    /// The greatest exact image stands for an orbit (the default), else the
    /// least ([`PLibrary::set_orbit_prefer_high`]).
    prefer_high: bool,
    /// None keeps the historical path byte-for-byte; the opt-in counter is
    /// request-local and shared only by that request's detached steppers.
    zero_pruning: Option<&'l ZeroPruningCounters>,
    /// fwd-opt: the request's setup tasks ([`OrderedStepper::warm`]).
    warm: &'l [WarmTask],
    /// eng-stage: Route steps are staged ([`route_staged_requested`]; never
    /// with the path census or the adjoint tail).
    staged: bool,
    /// vk5l WP1: `PUncoveredPolicy::Retain`: an Apply key the library cannot
    /// reduce becomes a retained residual terminal instead of the error.
    retain: bool,
    /// The request counts for the shared step memo (`step_memo::begin`): the
    /// memo cannot be replaced while it runs, so shared light handles stay
    /// valid. An uncounted request (one thread, or the layered mode / a test
    /// thread override on worker threads) takes light steps only on its
    /// one-thread calling thread (local handles; memo-audit class A-light).
    counted: bool,
}

/// Whether the request runs the opt-in path census (M5 R0 WP0).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PCensusMode {
    on: bool,
    keep_apply_keys: bool,
}

impl PCensusMode {
    pub(crate) const OFF: Self = Self {
        on: false,
        keep_apply_keys: false,
    };
}

/// Work of one detached step; with the path census on, its record.
#[derive(Debug, Default)]
pub(crate) struct PAccount {
    rule_applications: usize,
    census: Option<Box<PStepRecord>>,
}

impl<'l> PStepper<'l> {
    /// The path-census kind and id of a key: Route by presentation, Apply by
    /// owner class.
    fn census_id(key: &PKey) -> (PCensusKind, u64) {
        match key {
            PKey::Route { presentation, .. } => (0, u64::from(presentation.0)),
            PKey::Apply { class, .. } => (1, class.0),
            PKey::Stage { cell, .. } => (2, u64::from(*cell)),
        }
    }

    /// A 128-bit identity of a key (two independent SipHash-1-3 digests).
    fn census_hash(key: &PKey) -> u128 {
        use std::hash::{Hash, Hasher};
        let mut first = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut first);
        let mut second = std::collections::hash_map::DefaultHasher::new();
        0x9e37_79b9_7f4a_7c15_u64.hash(&mut second);
        key.hash(&mut second);
        (u128::from(first.finish()) << 64) | u128::from(second.finish())
    }

    /// The path-census record of one computed step (census on only).
    fn census_record(&self, key: &PKey, step: &OrderedStep<PKey>, nanos: u64) -> PStepRecord {
        let (kind, id) = Self::census_id(key);
        let (presentation, view) = match key {
            PKey::Route { presentation, view } => (Some(*presentation), view),
            PKey::Apply { class, view } => (
                self.engine.owner(*class).ok().map(|slot| slot.presentation),
                view,
            ),
            PKey::Stage { view, .. } => (None, view),
        };
        let parent_phase = self.phase(key).ok();
        let (mut lines, mut dots, mut rank) = (0_u32, 0_i64, 0_i64);
        let slots = view.slots();
        if let Some(presentation) = presentation
            && let Ok((powers, _)) = self.engine.split(presentation, &slots)
            && let Ok(shape) = self.engine.shape(presentation)
        {
            lines = u32::try_from(shape.line_count(shape.support(powers))).unwrap_or(u32::MAX);
            dots = powers.iter().filter(|&&p| p > 1).map(|&p| p - 1).sum();
            rank = powers.iter().filter(|&&p| p < 0).map(|&p| -p).sum();
        }
        let mut agg = PCensusAgg {
            steps: 1,
            nanos,
            terminals: step.terminals.len() as u64,
            ch_max: step.terms.len() as u64,
            empty: u64::from(step.terms.is_empty() && step.terminals.is_empty()),
            ..PCensusAgg::default()
        };
        for (child, coefficient) in &step.terms {
            match child {
                PKey::Apply { class, .. } if kind == 1 && class.0 == id => agg.ch_same += 1,
                PKey::Apply { .. } => agg.ch_apply += 1,
                PKey::Stage { .. } => agg.ch_route += 1,
                PKey::Route {
                    presentation: child_presentation,
                    view: child_view,
                } => {
                    agg.ch_route += 1;
                    let child_slots = child_view.slots();
                    let zero = self
                        .engine
                        .split(*child_presentation, &child_slots)
                        .ok()
                        .and_then(|(child_powers, _)| {
                            let support = self
                                .engine
                                .shape(*child_presentation)
                                .ok()?
                                .support(child_powers);
                            Some(matches!(
                                self.engine
                                    .sector(self.library, *child_presentation, support),
                                Ok(Sector::Zero)
                            ))
                        })
                        .unwrap_or(false);
                    agg.ch_zero += u64::from(zero);
                }
            }
            match (parent_phase, self.phase(child).ok()) {
                (Some(parent), Some(phase)) if phase < parent => agg.ch_earlier_phase += 1,
                (Some(parent), Some(phase)) if phase == parent => {
                    agg.ch_same_phase += 1;
                    let same_owner =
                        matches!(child, PKey::Apply { class, .. } if kind == 1 && class.0 == id);
                    agg.ch_foreign_same_phase += u64::from(!same_owner);
                }
                _ => {}
            }
            let terms = (coefficient.numerator.nterms() + coefficient.denominator.nterms()) as u64;
            agg.coeff_terms += terms;
            agg.coeff_terms_max = agg.coeff_terms_max.max(terms);
        }
        for coefficient in step.terminals.values() {
            let terms = (coefficient.numerator.nterms() + coefficient.denominator.nterms()) as u64;
            agg.coeff_terms += terms;
            agg.coeff_terms_max = agg.coeff_terms_max.max(terms);
        }
        let apply_view = match key {
            PKey::Apply { view, .. } if self.census.keep_apply_keys => {
                Some(view.slots().into_vec().into())
            }
            _ => None,
        };
        let route = match key {
            PKey::Route { presentation, view } => self.route_record(*presentation, view, step),
            PKey::Apply { .. } | PKey::Stage { .. } => None,
        };
        let phase = parent_phase.map_or(u32::MAX, |phase| u32::try_from(phase).unwrap_or(u32::MAX));
        PStepRecord {
            key: (phase, kind, id, lines, dots, rank),
            agg,
            apply_view,
            rule: None,
            scheme_rule: None,
            route,
        }
    }

    /// The route record of a Route key on a routed sector (census on only).
    fn route_record(
        &self,
        presentation: PresentationId,
        view: &PView,
        step: &OrderedStep<PKey>,
    ) -> Option<PRouteRecord> {
        let slots = view.slots();
        let (powers, _) = self.engine.split(presentation, &slots).ok()?;
        let support = self.engine.shape(presentation).ok()?.support(powers);
        match self.engine.sector(self.library, presentation, support) {
            Ok(Sector::Routed { .. }) => Some(PRouteRecord {
                presentation: presentation.0,
                support,
                numerator: powers.iter().map(|&p| p.min(0)).collect(),
                terms: step.terms.len() as u64,
            }),
            _ => None,
        }
    }

    /// The inflow of a phase at its start: its pending keys per `(kind, id)`,
    /// its pending Apply keys per (lines, dots, rank), and the pending keys of
    /// later phases.
    #[allow(clippy::type_complexity)]
    fn census_inflow(
        &self,
        event: &OrderedPhaseEvent<'_>,
    ) -> (
        BTreeMap<(PCensusKind, u64), u64>,
        BTreeMap<(u32, i64, i64), u64>,
        u64,
    ) {
        let mut inflow: BTreeMap<(PCensusKind, u64), u64> = BTreeMap::new();
        let mut profile: BTreeMap<(u32, i64, i64), u64> = BTreeMap::new();
        let mut later = 0_u64;
        for entry in event.frontier() {
            if entry.phase != event.phase {
                later += 1;
                continue;
            }
            let (kind, id, presentation) = match entry.stage {
                OrderedKeyStage::ClassRoute { class } => {
                    (0, class, u32::try_from(class).ok().map(PresentationId))
                }
                OrderedKeyStage::ClassApply { class } => (
                    1,
                    class,
                    self.engine
                        .owner(OwnerClassId(class))
                        .ok()
                        .map(|slot| slot.presentation),
                ),
                _ => (u8::MAX, 0, None),
            };
            *inflow.entry((kind, id)).or_default() += 1;
            if kind == 1
                && let Some(presentation) = presentation
                && let Ok((powers, _)) = self.engine.split(presentation, entry.integral.powers())
                && let Ok(shape) = self.engine.shape(presentation)
            {
                let lines =
                    u32::try_from(shape.line_count(shape.support(powers))).unwrap_or(u32::MAX);
                let dots = powers.iter().filter(|&&p| p > 1).map(|&p| p - 1).sum();
                let rank = powers.iter().filter(|&&p| p < 0).map(|&p| -p).sum();
                *profile.entry((lines, dots, rank)).or_default() += 1;
            }
        }
        (inflow, profile, later)
    }

    /// The census entry of owner `class`.
    fn census_owner(&self, class: u64) -> Option<PCensusOwner> {
        let class = OwnerClassId(class);
        let slot = self.engine.owner(class).ok()?;
        let owner = self.library.owner(class)?;
        Some(PCensusOwner {
            lane: format!("{:?}", owner.spec.lane),
            presentation: slot.presentation.0,
            t: slot.t,
            rank: slot.rank,
        })
    }

    fn owner(&self, class: OwnerClassId) -> Result<&'l POwner, PError> {
        self.library
            .owner(class)
            .ok_or_else(|| PError::MalformedLibrary(format!("no owner of class {:016x}", class.0)))
    }

    fn context(&self, owner: &'l POwner) -> PStepContext<'_> {
        PStepContext {
            library: self.library,
            owner,
            limits: &self.limits,
        }
    }

    fn route_t(&self, presentation: PresentationId, view: &PView) -> Result<usize, PError> {
        let mut slots = ViewSlots::new();
        view.slots_into(&mut slots);
        let (powers, _) = self.engine.split(presentation, &slots)?;
        let shape = self.engine.shape(presentation)?;
        Ok(shape.line_count(shape.support(powers)))
    }

    fn phase(&self, key: &PKey) -> Result<usize, PError> {
        let phases = self.engine.phases;
        match key {
            PKey::Route { presentation, view } => {
                Ok(phases.route(self.route_t(*presentation, view)?))
            }
            PKey::Apply { class, .. } => Ok(phases.apply(self.engine.owner(*class)?.t)),
            // eng-stage: the Route phase of the cell's source sector.
            PKey::Stage { cell, .. } => {
                let (presentation, support) = self.engine.stage_source(*cell)?;
                Ok(phases.route(self.engine.shape(presentation)?.line_count(support)))
            }
        }
    }

    fn priority(&self, key: &PKey) -> Result<PPriority, PError> {
        let (class, view) = match key {
            PKey::Apply { class, view } => (class, view),
            PKey::Route { presentation, view } if self.staged => {
                return self.staged_route_priority(*presentation, view);
            }
            PKey::Stage { cell, view } => return self.stage_priority(*cell, view),
            PKey::Route { .. } => {
                return Ok(PPriority {
                    rank: 0,
                    order: POrder::Lexicographic(Default::default()),
                });
            }
        };
        order_cache::lookup(self.engine.uid, class.0, &view.packed, || {
            let slot = self.engine.owner(*class)?;
            let slots = view.slots();
            let (powers, _) = self.engine.split(slot.presentation, &slots)?;
            let owner = self.owner(*class)?;
            let order = match owner.program(self.library)? {
                OwnerProgram::Lane(lane) => lane.order_key(&self.context(owner), powers)?,
                // The step of this key is the typed error, unless the key cancels.
                OwnerProgram::Missing { .. } => default_order_key(&owner.spec, powers)?,
            };
            Ok(PPriority {
                rank: slot.rank,
                order: POrder::new(order),
            })
        })
    }

    /// eng-stage: the numerator power of a Route key outside its support.
    fn staged_rank(powers: &[i64], support: u64) -> i64 {
        powers
            .iter()
            .enumerate()
            .filter(|&(slot, &power)| power < 0 && support >> slot & 1 == 0)
            .map(|(_, &power)| -power)
            .sum()
    }

    /// eng-stage: whether the step of a Route key is staged: a routed
    /// sector and at least two numerator powers (one power is one stage:
    /// today's step).
    fn takes_stages(&self, presentation: PresentationId, view: &PView) -> bool {
        let mut slots = ViewSlots::new();
        view.slots_into(&mut slots);
        let Ok((powers, _)) = self.engine.split(presentation, &slots) else {
            return false;
        };
        let Ok(shape) = self.engine.shape(presentation) else {
            return false;
        };
        let support = shape.support(powers);
        self.engine.routed_cell(presentation, support).is_some()
            && Self::staged_rank(powers, support) >= 2
    }

    /// eng-stage: the priority of a Route key in a staged run: the keys of
    /// a routed sector form the group of its cell (larger cell first) and
    /// come before the cell's Stage keys ([`Self::stage_priority`]); the
    /// others keep today's (the least).
    fn staged_route_priority(
        &self,
        presentation: PresentationId,
        view: &PView,
    ) -> Result<PPriority, PError> {
        let mut slots = ViewSlots::new();
        view.slots_into(&mut slots);
        let (powers, _) = self.engine.split(presentation, &slots)?;
        let support = self.engine.shape(presentation)?.support(powers);
        let mut order = OrderEntries::new();
        if let Some(cell) = self.engine.routed_cell(presentation, support) {
            order.push(i64::from(cell));
            order.push(i64::MAX);
        }
        Ok(PPriority {
            rank: 0,
            order: POrder::Lexicographic(order),
        })
    }

    /// eng-stage: `(cell, -(k + 1), e)` for a Stage key whose next variable
    /// is the `k`-th of its cell's order with `e` powers left: inside the
    /// cell's group below its Route keys, the variables in order, the top
    /// power first. Every child is strictly below its parent (one power
    /// less, or a later variable), and equal keys have equal priorities, so
    /// every contribution to an intermediate arrives before it is popped.
    fn stage_priority(&self, cell: u32, view: &PView) -> Result<PPriority, PError> {
        let data = self.stage_cell(cell)?;
        let mut slots = ViewSlots::new();
        view.slots_into(&mut slots);
        let remaining = slots
            .get(data.owner_arity..data.owner_arity + data.vars.len())
            .ok_or_else(|| PError::MalformedLibrary("a staged Route key too short".to_owned()))?;
        let (k, e) = data
            .order
            .iter()
            .enumerate()
            .find_map(|(k, &v)| (remaining[v] > 0).then_some((k, remaining[v])))
            .ok_or_else(|| {
                PError::MalformedLibrary(
                    "a staged Route key with nothing left to expand".to_owned(),
                )
            })?;
        let mut order = OrderEntries::new();
        order.push(i64::from(cell));
        order.push(-(k as i64) - 1);
        order.push(e);
        Ok(PPriority {
            rank: 0,
            order: POrder::Lexicographic(order),
        })
    }

    /// The compiled route of a routed sector (as [`Self::route_step`]
    /// compiles it).
    fn prepared_route(
        &self,
        presentation: PresentationId,
        support: u64,
        map: &SignedAffineLoopMap,
        owner: &OwnerSlot,
    ) -> Result<&'l Prepared, PError> {
        let engine: &'l PEngine = self.engine;
        let source = self.library.presentation(presentation);
        let target = self.library.presentation(owner.presentation);
        engine
            .route_cell(presentation, support)
            .ok_or_else(|| {
                PError::MalformedLibrary(format!(
                    "sector {support:#x} of presentation {} has no route cell",
                    presentation.0
                ))
            })?
            .get_or_init(|| {
                crate::prof!(RouteCompile);
                restored_route(self.library, source, target, map, support, owner.support)
                    .unwrap_or_else(|| compile_route(source, target, map, support, owner.support))
            })
    }

    /// eng-stage: the staged transport of `cell` (built on first use: one
    /// [`Prepared::factor_expansion`] of one power per variable).
    fn stage_cell(&self, cell: u32) -> Result<&'l StageCell, PError> {
        let engine: &'l PEngine = self.engine;
        let slot = engine
            .stage
            .as_ref()
            .and_then(|stage| stage.cells.get(cell as usize))
            .ok_or_else(|| {
                PError::MalformedLibrary(format!(
                    "a staged Route key names the unknown cell {cell} (staged transport off?)"
                ))
            })?;
        if let Some(built) = slot.get() {
            return Ok(built);
        }
        let (presentation, support) = engine.stage_source(cell)?;
        let Sector::Routed { class, map } = engine.sector(self.library, presentation, support)?
        else {
            return Err(PError::MalformedLibrary(format!(
                "stage cell {cell} (sector {support:#x} of presentation {}) is not routed",
                presentation.0
            )));
        };
        let owner = engine.owner(class)?;
        let prepared = self.prepared_route(presentation, support, map, owner)?;
        let source = engine.shape(presentation)?;
        let limits = ExpansionLimits {
            diagnostics_enabled: self.limits.diagnostics_enabled,
            exact_algebra: self.limits.exact_algebra,
            ..Default::default()
        };
        let vars: Vec<usize> = (0..source.arity)
            .filter(|&slot| support >> slot & 1 == 0)
            .collect();
        let mut terms = Vec::with_capacity(vars.len());
        for &axis in &vars {
            let expansion = prepared.factor_expansion(axis, 1, limits)?;
            let mut row = Vec::with_capacity(expansion.len());
            for endpoint in expansion.iter() {
                // One power of an affine form: the constant, or one D'_l
                // (the key -1 on axis l).
                let mut line = None;
                for (target, &power) in endpoint.key().powers().iter().enumerate() {
                    match power {
                        0 => {}
                        -1 if line.is_none() => line = Some(target),
                        _ => {
                            return Err(PError::MalformedLibrary(format!(
                                "stage cell {cell}: one power of slot {axis} expands to {:?}",
                                endpoint.key().powers()
                            )));
                        }
                    }
                }
                let coefficient = endpoint.coefficient().clone();
                if coefficient.is_zero() {
                    continue;
                }
                let index = engine.stage_coefficient_index(&coefficient)?;
                row.push(StageTerm {
                    slot: line,
                    coefficient,
                    index,
                });
            }
            terms.push(row.into_boxed_slice());
        }
        // Fewest terms first, ties by slot (lane stage's "small" order).
        let mut order: Vec<usize> = (0..vars.len()).collect();
        order.sort_by_key(|&v| (terms[v].len(), vars[v]));
        let built = Arc::new(StageCell {
            class,
            owner_presentation: owner.presentation,
            owner_support: owner.support,
            owner_arity: engine.shape(owner.presentation)?.arity,
            vars: vars.into_boxed_slice(),
            order: order.into_boxed_slice(),
            terms: terms.into_boxed_slice(),
        });
        let _ = slot.set(built);
        slot.get()
            .map(|built| &**built)
            .ok_or_else(|| PError::Contract("a stage cell was not kept".to_owned()))
    }

    /// eng-stage: the hereditary zero subsets of the owner support of
    /// `cell` (pruning of intermediates), `None` without pruning or for an
    /// owner support of more than 24 non-forced slots.
    fn hereditary_zero(&self, cell: &StageCell) -> Option<&'l HereditaryZero> {
        if self.zero_pruning.is_none() || !raw_zero_enabled() {
            return None;
        }
        let engine: &'l PEngine = self.engine;
        let slot = engine.stage.as_ref()?.hereditary.get(&cell.class)?;
        slot.get_or_init(|| {
            let shape = engine.shape(cell.owner_presentation).ok()?;
            let free: Vec<usize> = (0..64_usize)
                .filter(|&slot| (cell.owner_support & !shape.forced) >> slot & 1 == 1)
                .collect();
            if free.len() > 24 {
                return None;
            }
            let count = 1_usize << free.len();
            let mut set = vec![0_u64; count.div_ceil(64)];
            // Increasing order: every proper subset of `x` comes before it.
            for x in 0..count {
                let mut support = shape.forced;
                for (bit, &slot) in free.iter().enumerate() {
                    if x >> bit & 1 == 1 {
                        support |= 1 << slot;
                    }
                }
                let mut hereditary = matches!(
                    engine.sector(self.library, cell.owner_presentation, support),
                    Ok(Sector::Zero)
                );
                let mut rest = x;
                while hereditary && rest != 0 {
                    let bit = rest & rest.wrapping_neg();
                    rest &= rest - 1;
                    let below = x & !bit;
                    hereditary = set[below >> 6] >> (below & 63) & 1 == 1;
                }
                if hereditary {
                    set[x >> 6] |= 1 << (x & 63);
                }
            }
            Some(Arc::new(HereditaryZero {
                free: free.into_boxed_slice(),
                set: set.into_boxed_slice(),
            }))
        })
        .as_deref()
    }

    /// eng-stage: the first stage of a staged Route key: its base (positive
    /// and forced powers on their owner slots) and its numerator exponents.
    fn staged_route_step(
        &self,
        presentation: PresentationId,
        support: u64,
        prepared: &Prepared,
        powers: &[i64],
        tag_slots: &[i64],
    ) -> Result<OrderedStep<PKey>, PError> {
        let cell = self
            .engine
            .routed_cell(presentation, support)
            .ok_or_else(|| PError::Contract("a staged Route key off a routed sector".to_owned()))?;
        let data = self.stage_cell(cell)?;
        stage_stats::add(&stage_stats::ROUTES, 1);
        let mut base = Vec::with_capacity(data.owner_arity);
        prepared.layered_base_powers(powers, &mut base)?;
        // Every positive power is in the support: the variables hold <= 0.
        let mut remaining: SmallVec<[i64; 24]> =
            data.vars.iter().map(|&axis| -powers[axis].min(0)).collect();
        self.expand_stage(cell, data, &base, &mut remaining, tag_slots)
    }

    /// eng-stage: the step of a Stage key: its next power.
    fn stage_step(&self, cell: u32, view: &PView) -> Result<OrderedStep<PKey>, PError> {
        crate::prof!(RouteStep);
        let data = self.stage_cell(cell)?;
        stage_stats::add(&stage_stats::STEPS, 1);
        let mut slots = ViewSlots::new();
        view.slots_into(&mut slots);
        let (arity, vars) = (data.owner_arity, data.vars.len());
        if slots.len() < arity + vars || slots.len() > arity + vars + P_GAMMA_TAG_WIDTH {
            return Err(PError::MalformedLibrary(format!(
                "a staged Route key of cell {cell} has {} slots",
                slots.len()
            )));
        }
        let (owner, rest) = slots.split_at(arity);
        let (remaining, tag) = rest.split_at(vars);
        let mut remaining: SmallVec<[i64; 24]> = SmallVec::from_slice(remaining);
        self.expand_stage(cell, data, owner, &mut remaining, tag)
    }

    /// eng-stage: one stage of the key `(owner, remaining, tag)` of `cell`:
    /// one power of the next variable times the key. Before the last power
    /// the children are Stage keys (an intermediate whose owner support is
    /// hereditarily zero is dropped: every final child it reaches would be
    /// dropped by [`Self::raw_known_zero`]); the last power emits the
    /// children of [`Self::route_step`], through the same zero test and
    /// canonicalisation.
    #[allow(clippy::mutable_key_type)] // PKey views cache their IntegralKey lazily; Hash/Ord read only the packed powers (rr-alloc)
    fn expand_stage(
        &self,
        cell: u32,
        data: &StageCell,
        owner: &[i64],
        remaining: &mut SmallVec<[i64; 24]>,
        tag: &[i64],
    ) -> Result<OrderedStep<PKey>, PError> {
        crate::prof!(RouteChildren);
        let engine = self.engine;
        let v = data
            .order
            .iter()
            .copied()
            .find(|&v| remaining[v] > 0)
            .ok_or_else(|| {
                PError::MalformedLibrary(
                    "a staged Route key with nothing left to expand".to_owned(),
                )
            })?;
        remaining[v] -= 1;
        let last = remaining.iter().all(|&e| e == 0);
        let tag = &tag[..tag
            .iter()
            .rposition(|&slot| slot != 0)
            .map_or(0, |at| at + 1)];
        let shape = engine.shape(data.owner_presentation)?;
        if owner.len() != data.owner_arity || tag.len() > P_GAMMA_TAG_WIDTH {
            return Err(PError::MalformedLibrary(
                "a staged Route key of another owner arity".to_owned(),
            ));
        }
        let light_on = light::enabled();
        let mut step = OrderedStep::default();
        let mut target: SmallVec<[i64; 24]> = SmallVec::from_slice(owner);
        let place = |term: &StageTerm, target: &mut SmallVec<[i64; 24]>| {
            target.clear();
            target.extend_from_slice(owner);
            if let Some(slot) = term.slot {
                target[slot] -= 1;
            }
        };
        if last {
            let mut dense = [0_i64; P_GAMMA_TAG_WIDTH];
            dense[..tag.len()].copy_from_slice(tag);
            let tag = GammaTag::decode_dense(&dense)?;
            let context = self.library.coefficient_context();
            if light_on {
                let mut pairs: Vec<(PKey, u64)> = Vec::with_capacity(data.terms[v].len());
                for term in data.terms[v].iter() {
                    place(term, &mut target);
                    let support = shape.support(&target);
                    if support != data.owner_support
                        && self.raw_known_zero(data.owner_presentation, support)
                    {
                        continue;
                    }
                    let (child, negative) = if support == data.owner_support {
                        self.apply_key_with(data.class, &target, &tag, false, |b| !b)?
                    } else {
                        self.route_child_with(data.owner_presentation, &target, &tag, false, |b| {
                            !b
                        })?
                    };
                    let keep = match self.zero_pruning {
                        Some(counters) => self.keep_canonical_key(&child, counters)?,
                        None => true,
                    };
                    if keep {
                        pairs.push((child, light::stage(term.index, negative)));
                    }
                }
                pairs.sort_by(|a, b| a.0.cmp(&b.0));
                // Children met twice (canonical images) are materialised and
                // summed, the others stay light (as in `route_step`).
                let mut single = Vec::with_capacity(pairs.len());
                let mut repeated: Vec<(PKey, Coefficient)> = Vec::new();
                let mut pairs = pairs.into_iter().peekable();
                while let Some((key, handle)) = pairs.next() {
                    if pairs.peek().is_none_or(|(next, _)| *next != key) && {
                        repeated.last().is_none_or(|(last, _)| *last != key)
                    } {
                        single.push((key, handle));
                        continue;
                    }
                    let value = OrderedStepper::light_value(self, handle).ok_or_else(|| {
                        PError::Contract("a stage handle names no coefficient".to_owned())
                    })?;
                    repeated.push((key, value));
                }
                step.terms = merge_all(context, &self.limits, repeated)?;
                stage_stats::add(&stage_stats::TERMS, step.terms.len() + single.len());
                light::put(single);
            } else {
                let mut pairs: Vec<(PKey, Coefficient)> = Vec::with_capacity(data.terms[v].len());
                for term in data.terms[v].iter() {
                    place(term, &mut target);
                    let support = shape.support(&target);
                    if support != data.owner_support
                        && self.raw_known_zero(data.owner_presentation, support)
                    {
                        continue;
                    }
                    let (child, coefficient) = if support == data.owner_support {
                        self.apply_key(data.class, &target, &tag, term.coefficient.clone())?
                    } else {
                        self.route_child(
                            data.owner_presentation,
                            &target,
                            &tag,
                            term.coefficient.clone(),
                        )?
                    };
                    if self.keep_canonical_child(&child, &coefficient)? {
                        pairs.push((child, coefficient));
                    }
                }
                step.terms = merge_all(context, &self.limits, pairs)?;
                stage_stats::add(&stage_stats::TERMS, step.terms.len());
            }
            return Ok(step);
        }
        let zero = self.hereditary_zero(data);
        let mut slots = ViewSlots::new();
        let mut light_children: Vec<(PKey, u64)> = Vec::new();
        for term in data.terms[v].iter() {
            place(term, &mut target);
            let support = shape.support(&target);
            if support != data.owner_support
                && support & !data.owner_support == 0
                && zero.is_some_and(|zero| zero.contains(support))
            {
                stage_stats::add(&stage_stats::PRUNED, 1);
                continue;
            }
            slots.clear();
            slots.extend_from_slice(&target);
            slots.extend_from_slice(remaining);
            slots.extend_from_slice(tag);
            let child = PKey::Stage {
                cell,
                view: PView::new(&slots),
            };
            if light_on {
                light_children.push((child, light::stage(term.index, false)));
            } else {
                step.terms.insert(child, term.coefficient.clone());
            }
        }
        if light_on {
            // Distinct monomials: distinct children; sorted, as light
            // children are handed over.
            light_children.sort_by(|a, b| a.0.cmp(&b.0));
            stage_stats::add(&stage_stats::TERMS, light_children.len());
            light::put(light_children);
        } else {
            stage_stats::add(&stage_stats::TERMS, step.terms.len());
        }
        Ok(step)
    }

    #[allow(clippy::mutable_key_type)] // PKey views cache their IntegralKey lazily; Hash/Ord read only the packed powers (rr-alloc)
    fn route_step(
        &self,
        presentation: PresentationId,
        view: &PView,
    ) -> Result<OrderedStep<PKey>, PError> {
        crate::prof!(RouteStep);
        let engine = self.engine;
        let slots = view.slots();
        let (powers, tag_slots) = engine.split(presentation, &slots)?;
        let support = engine.shape(presentation)?.support(powers);
        let mut step = OrderedStep::default();
        let (class, map) = match engine.sector(self.library, presentation, support)? {
            Sector::Zero => return Ok(step),
            Sector::Owner(class) => {
                let one = self.library.coefficient_context().one();
                let (key, coefficient) = if self.canonical {
                    let tag = GammaTag::decode_dense(tag_slots)?;
                    self.apply_key(class, powers, &tag, one)?
                } else {
                    (
                        PKey::Apply {
                            class,
                            view: view.clone(),
                        },
                        one,
                    )
                };
                step.terms.insert(key, coefficient);
                return Ok(step);
            }
            Sector::Routed { class, map } => (class, map),
        };
        let owner = engine.owner(class)?;
        let source = self.library.presentation(presentation);
        let target = self.library.presentation(owner.presentation);
        let prepared = engine
            .route_cell(presentation, support)
            .ok_or_else(|| {
                PError::MalformedLibrary(format!(
                    "sector {support:#x} of presentation {} has no route cell",
                    presentation.0
                ))
            })?
            .get_or_init(|| {
                crate::prof!(RouteCompile);
                restored_route(self.library, source, target, map, support, owner.support)
                    .unwrap_or_else(|| compile_route(source, target, map, support, owner.support))
            })?;
        // eng-stage: two or more numerator powers go through the stages.
        if self.staged && Self::staged_rank(powers, support) >= 2 {
            return self.staged_route_step(presentation, support, prepared, powers, tag_slots);
        }
        let limits = ExpansionLimits {
            diagnostics_enabled: self.limits.diagnostics_enabled,
            exact_algebra: self.limits.exact_algebra,
            ..Default::default()
        };
        let tag = GammaTag::decode_dense(tag_slots)?;
        let context = self.library.coefficient_context();
        let shape = engine.shape(owner.presentation)?;
        let child =
            |powers: &[i64], coefficient: Coefficient| -> Result<(PKey, Coefficient), PError> {
                // A numerator can pinch a line of the owner: that is a subsector
                // of its presentation, routed by the census in a later phase.
                // With canonicalisation on (M5 R0 A2) the key is the least exact
                // image under the sector's automorphisms and the weight carries its
                // sign; the memoised expansion below is taken before this, so the
                // memo is independent of canonicalisation (M5 batch 3).
                if shape.support(powers) == owner.support {
                    self.apply_key(class, powers, &tag, coefficient)
                } else {
                    self.route_child(owner.presentation, powers, &tag, coefficient)
                }
            };
        let direct = |terms: &mut StepTerms<PKey>| -> Result<(), PError> {
            crate::prof!(RouteTransport);
            let key = IntegralKey::try_from_preallocated(powers.to_vec())
                .map_err(|error| PError::MalformedLibrary(error.to_string()))?;
            let mapped = prepared.transport(&key, limits)?;
            for endpoint in mapped.terms() {
                let (child, coefficient) =
                    child(endpoint.key().powers(), endpoint.coefficient().clone())?;
                if self.keep_canonical_child(&child, &coefficient)? {
                    merge_terms(context, &self.limits, terms, child, coefficient)?;
                }
            }
            Ok(())
        };
        let mode = super::step_memo::effective_mode();
        if mode == super::step_memo::MemoMode::Off {
            direct(&mut step.terms)?;
            return Ok(step);
        }
        // rr-alloc memo: the transport of a key is its layered base (the
        // positive and forced powers, placed on their target axes) times the
        // expansion of the numerator factors of its non-forced negative axes
        // (`Prepared::layered_base`). The expansion is memoised under the
        // non-positive powers, relative to their own base (forced negative
        // powers only), so the base of `powers` plus a memoised endpoint is an
        // endpoint of `prepared.transport(powers)`, with its coefficient.
        let mut memo_key = super::step_memo::MemoKey::new();
        memo_key.push(engine.uid as i64);
        memo_key.push(i64::from(presentation.0));
        memo_key.push(support as i64);
        memo_key.extend(powers.iter().map(|&p| p.min(0)));
        #[cfg(feature = "fwd-profile")]
        let memo_scope = crate::prof::Scope::enter(crate::prof::Cat::MemoRoute);
        let lookup = super::step_memo::route_lookup(&memo_key, self.limits.exact_algebra, || {
            crate::prof!(RouteTransport);
            let numerator: Vec<i64> = powers.iter().map(|&p| p.min(0)).collect();
            let mut base = Vec::new();
            prepared.layered_base_powers(&numerator, &mut base)?;
            let numerator = IntegralKey::try_from_preallocated(numerator)
                .map_err(|error| PError::MalformedLibrary(error.to_string()))?;
            let mapped = prepared.transport(&numerator, limits)?;
            let mut offsets = Vec::with_capacity(mapped.terms().len() * base.len());
            let mut coefficients = Vec::with_capacity(mapped.terms().len());
            for endpoint in mapped.terms() {
                offsets.extend(
                    endpoint
                        .key()
                        .powers()
                        .iter()
                        .zip(&base)
                        .map(|(power, base)| power - base),
                );
                coefficients.push(endpoint.coefficient().clone());
            }
            Ok((base.len(), offsets, coefficients))
        })?;
        #[cfg(feature = "fwd-profile")]
        drop(memo_scope);
        let expansion = match lookup {
            super::step_memo::RouteLookup::Held(expansion) => expansion,
            super::step_memo::RouteLookup::Direct => {
                direct(&mut step.terms)?;
                return Ok(step);
            }
            // walk1 (batch-5 WK-3): computed and not kept by the memo (an
            // offset beyond i8, or a coefficient or the entry refused under
            // its bounds): the step is built from it as from a memo entry
            // (the materialised path below), not transported a second time.
            super::step_memo::RouteLookup::Computed(arity, offsets, coefficients) => {
                let mut base = Vec::with_capacity(engine.width);
                prepared.layered_base_powers(powers, &mut base)?;
                if base.len() != arity {
                    return Err(PError::MalformedLibrary(
                        "a computed route expansion of another arity".to_owned(),
                    ));
                }
                let mut target: SmallVec<[i64; 24]> = SmallVec::new();
                let mut pairs: Vec<(PKey, Coefficient)> = Vec::with_capacity(coefficients.len());
                for (relative, coefficient) in offsets.chunks(arity.max(1)).zip(coefficients) {
                    target.clear();
                    target.extend(
                        base.iter()
                            .zip(relative)
                            .map(|(base, &relative)| base + relative),
                    );
                    let target_support = shape.support(&target);
                    if target_support != owner.support
                        && self.raw_known_zero(owner.presentation, target_support)
                        && !coefficient.is_zero()
                    {
                        continue;
                    }
                    let (child, coefficient) = child(&target, coefficient)?;
                    if self.keep_canonical_child(&child, &coefficient)? {
                        pairs.push((child, coefficient));
                    }
                }
                step.terms = merge_all(context, &self.limits, pairs)?;
                if mode == super::step_memo::MemoMode::Check {
                    let mut reference = StepTerms::new();
                    direct(&mut reference)?;
                    if reference != step.terms {
                        return Err(super::step_memo::mismatch("computed route expansion"));
                    }
                }
                return Ok(step);
            }
        };
        let mut base = Vec::with_capacity(engine.width);
        prepared.layered_base_powers(powers, &mut base)?;
        if base.len() != expansion.arity {
            return Err(PError::MalformedLibrary(
                "a memoised route expansion of another arity".to_owned(),
            ));
        }
        let mut target: SmallVec<[i64; 24]> = SmallVec::new();
        if mode != super::step_memo::MemoMode::Check && light::enabled() {
            let local = matches!(expansion, super::step_memo::Held::Local(..));
            // fwd-opt light step: children of the shared memo carry a handle
            // (memo index, sign) instead of a materialised coefficient; only
            // children met twice are materialised and summed.
            let mut pairs: Vec<(PKey, u64)> = Vec::with_capacity(expansion.coefficients.len());
            for (relative, &index) in expansion
                .offsets
                .chunks(expansion.arity.max(1))
                .zip(&expansion.coefficients)
            {
                target.clear();
                target.extend(
                    base.iter()
                        .zip(relative)
                        .map(|(base, &relative)| base + i64::from(relative)),
                );
                let target_support = shape.support(&target);
                if target_support != owner.support
                    && self.raw_known_zero(owner.presentation, target_support)
                {
                    continue;
                }
                let (child, negative) = if target_support == owner.support {
                    self.apply_key_with(class, &target, &tag, false, |b| !b)?
                } else {
                    self.route_child_with(owner.presentation, &target, &tag, false, |b| !b)?
                };
                let keep = match self.zero_pruning {
                    Some(counters) => self.keep_canonical_key(&child, counters)?,
                    None => true,
                };
                if keep {
                    pairs.push((child, light::handle(index, negative, local)));
                }
            }
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            let mut single = Vec::with_capacity(pairs.len());
            let mut repeated: Vec<(PKey, Coefficient)> = Vec::new();
            super::step_memo::coefficients_of(&expansion, |values| {
                let mut at = 0;
                while at < pairs.len() {
                    let end = at
                        + pairs[at..]
                            .iter()
                            .take_while(|(key, _)| *key == pairs[at].0)
                            .count();
                    if end - at == 1 {
                        single.push(pairs[at].clone());
                    } else {
                        for (key, handle) in &pairs[at..end] {
                            let (index, negative) = light::split(*handle);
                            let value = values(index);
                            repeated.push((key.clone(), if negative { -value } else { value }));
                        }
                    }
                    at = end;
                }
            })?;
            step.terms = merge_all(context, &self.limits, repeated)?;
            light::put(single);
            return Ok(step);
        }
        let mut pairs: Vec<(PKey, Coefficient)> = Vec::with_capacity(expansion.coefficients.len());
        super::step_memo::coefficients_of(&expansion, |values| -> Result<(), PError> {
            crate::prof!(RouteChildren);
            for (relative, &coefficient) in expansion
                .offsets
                .chunks(expansion.arity.max(1))
                .zip(&expansion.coefficients)
            {
                target.clear();
                target.extend(
                    base.iter()
                        .zip(relative)
                        .map(|(base, &relative)| base + i64::from(relative)),
                );
                let target_support = shape.support(&target);
                if target_support != owner.support
                    && self.raw_known_zero(owner.presentation, target_support)
                    && !values(coefficient).is_zero()
                {
                    continue;
                }
                let (child, coefficient) = child(&target, values(coefficient))?;
                if self.keep_canonical_child(&child, &coefficient)? {
                    pairs.push((child, coefficient));
                }
            }
            Ok(())
        })??;
        step.terms = merge_all(context, &self.limits, pairs)?;
        if mode == super::step_memo::MemoMode::Check {
            let mut reference = StepTerms::new();
            direct(&mut reference)?;
            if reference != step.terms {
                return Err(super::step_memo::mismatch("route expansion"));
            }
        }
        Ok(step)
    }

    fn apply_step(&self, class: OwnerClassId, view: &PView) -> Result<OrderedStep<PKey>, PError> {
        match self.apply_step_inner(class, view) {
            // vk5l WP1 (decision Q9): Retain keeps the key as a residual.
            Err(error) if self.retain => {
                let Some((_, key)) = error.retainable() else {
                    return Err(error);
                };
                let key = key.clone();
                let slot = self.engine.owner(class)?;
                let slots = view.slots();
                let (_, tag_slots) = self.engine.split(slot.presentation, &slots)?;
                let tag = GammaTag::decode_dense(tag_slots)?;
                let terminal = self.library.retain(class, key, error)?;
                let one = self.library.coefficient_context().one();
                self.ordered_step(PStepOut {
                    terminals: vec![(terminal, tag, one)],
                    ..PStepOut::default()
                })
            }
            other => other,
        }
    }

    fn apply_step_inner(
        &self,
        class: OwnerClassId,
        view: &PView,
    ) -> Result<OrderedStep<PKey>, PError> {
        crate::prof!(ApplyStep);
        let slot = self.engine.owner(class)?;
        let slots = view.slots();
        let (powers, tag_slots) = self.engine.split(slot.presentation, &slots)?;
        if self.engine.shape(slot.presentation)?.support(powers) != slot.support {
            return Err(PError::MalformedLibrary(format!(
                "Apply key {powers:?} outside the support {:#x} of its owner",
                slot.support
            )));
        }
        // vk5l WP1 (decision Q8): a node declared not closed names itself.
        if let Some(open) = self.library.open_node(class) {
            return Err(PError::NodeNotClosed {
                class,
                node: open.node.clone(),
                key: IntegralKey::try_new(powers.iter().copied())
                    .map_err(|error| PError::Contract(error.to_string()))?,
                status: open.status.clone(),
                request: None,
            });
        }
        let owner = self.owner(class)?;
        let lane = match owner.program(self.library)? {
            OwnerProgram::Lane(lane) => lane,
            OwnerProgram::Missing { ledger } => {
                return Err(PError::MissingOwner {
                    class,
                    ledger: *ledger,
                });
            }
        };
        if canon_stats::enabled() {
            self.canon_coverage(class, slot.presentation, powers);
        }
        let tag = GammaTag::decode_dense(tag_slots)?;
        let key = PKeyView {
            presentation: slot.presentation,
            powers,
            tag: &tag,
        };
        let output = {
            #[cfg(feature = "fwd-profile")]
            let _lane = {
                use crate::prof::Cat;
                crate::prof::Scope::enter(match lane.lane() {
                    OwnerLane::Insertion => Cat::LaneInsertion,
                    OwnerLane::SeriesParallel => Cat::LaneSeriesParallel,
                    OwnerLane::Triangle => Cat::LaneTriangle,
                    OwnerLane::Carpet => Cat::LaneCarpet,
                    OwnerLane::Diamond => Cat::LaneDiamond,
                    OwnerLane::Scheme => Cat::LaneScheme,
                    OwnerLane::Custom => Cat::LaneCustom,
                    _ => Cat::LaneOther,
                })
            };
            lane.step(&self.context(owner), &key)?
        };
        self.ordered_step(output)
    }

    /// fwd-opt diagnostics (`RUSTRED_P_CANON_STATS=<file>`): how the owner's
    /// automorphisms act on this stepped Apply key (see `canon_stats`).
    fn canon_coverage(&self, class: OwnerClassId, presentation: PresentationId, powers: &[i64]) {
        let Ok(orbit) = self.orbit(class) else {
            return;
        };
        let Ok(shape) = self.engine.shape(presentation) else {
            return;
        };
        let n = powers.len();
        let line = |slot: usize| shape.lines >> slot & 1 == 1;
        let (mut exact, mut inexact, mut better) = (0u64, 0u64, false);
        let own: Vec<i64> = (0..n)
            .map(|i| if line(i) { powers[i].max(0) } else { 0 })
            .collect();
        for action in &orbit.actions {
            if action.len() < n {
                continue;
            }
            let is_exact = powers
                .iter()
                .zip(action.iter())
                .all(|(&power, image)| power == 0 || image.is_some());
            if is_exact {
                exact += 1;
                continue;
            }
            inexact += 1;
            // The image of the line part (lines always map onto lines).
            let mut image = vec![0i64; n];
            for slot in (0..n).filter(|&slot| line(slot) && powers[slot] > 0) {
                if let Some((target, _)) = action[slot] {
                    image[usize::from(target)] = powers[slot];
                }
            }
            let below = if self.prefer_high {
                image > own
            } else {
                image < own
            };
            better |= below;
        }
        canon_stats::record(class.0, orbit.actions.len() as u64, exact, inexact, better);
    }

    /// The Apply key of `powers` with `tag` on the sector of `class`, and the
    /// weight `coefficient` carries onto it: with canonicalisation on, the
    /// least exact image of the key under the owner's automorphisms
    /// ([`super::orbit`]), the weight times its sign.
    fn apply_key(
        &self,
        class: OwnerClassId,
        powers: &[i64],
        tag: &GammaTag,
        coefficient: Coefficient,
    ) -> Result<(PKey, Coefficient), PError> {
        self.apply_key_with(class, powers, tag, coefficient, |c| -c)
    }

    /// `apply_key` for any weight with a sign flip (fwd-opt: a bare sign).
    fn apply_key_with<C>(
        &self,
        class: OwnerClassId,
        powers: &[i64],
        tag: &GammaTag,
        coefficient: C,
        negate: fn(C) -> C,
    ) -> Result<(PKey, C), PError> {
        crate::prof_fine!(CanonApply);
        if self.canonical
            && !self.orbit(class)?.actions.is_empty()
            && let Some((image, negative)) = canon_cache::lookup(
                self.engine.uid,
                (1 << 63) | (class.0 & !(1 << 63)),
                u8::from(self.prefer_high),
                powers,
                || {
                    let moved = self.canonical_powers(class, powers)?;
                    canon_counts::computed(false, moved.as_ref(), || {
                        format!("apply\t{:016x}\t{powers:?}", class.0)
                    });
                    Ok(moved)
                },
            )?
        {
            // A sign flip of a coefficient the library already sealed: same
            // variables, degrees and sizes, so no new authentication (M5 R0 A2).
            let coefficient = if negative {
                negate(coefficient)
            } else {
                coefficient
            };
            return Ok((
                PKey::Apply {
                    class,
                    view: crate::prof_wrap_fine!(CanonKey, self.engine.view(&image, tag))?,
                },
                coefficient,
            ));
        }
        Ok((
            PKey::Apply {
                class,
                view: crate::prof_wrap_fine!(CanonKey, self.engine.view(powers, tag))?,
            },
            coefficient,
        ))
    }

    /// The Route key of `powers` with `tag` on `presentation`, and the weight
    /// `coefficient` carries onto it: with canonicalisation on and on a routed
    /// sector, the least exact image of the key under the sector's
    /// automorphisms ([`super::orbit::routed_orbit`]), the weight times its
    /// sign. A Route key has no order inside its phase, and every image has
    /// the same lines, so any image may stand for the key.
    fn route_child(
        &self,
        presentation: PresentationId,
        powers: &[i64],
        tag: &GammaTag,
        coefficient: Coefficient,
    ) -> Result<(PKey, Coefficient), PError> {
        self.route_child_with(presentation, powers, tag, coefficient, |c| -c)
    }

    /// `route_child` for any weight with a sign flip (fwd-opt: a bare sign).
    fn route_child_with<C>(
        &self,
        presentation: PresentationId,
        powers: &[i64],
        tag: &GammaTag,
        coefficient: C,
        negate: fn(C) -> C,
    ) -> Result<(PKey, C), PError> {
        crate::prof_fine!(CanonRoute);
        if self.canonical_routes && self.route_has_group(presentation, powers)? {
            // First across the subsectors of the presentation, then inside the
            // sector reached (its own automorphisms can be more than the
            // presentation's); each step is exact, the signs compose.
            let image = canon_cache::lookup(
                self.engine.uid,
                u64::from(presentation.0),
                u8::from(self.prefer_high),
                powers,
                || {
                    let across = self.canonical_in_presentation(presentation, powers)?;
                    let base = across
                        .as_ref()
                        .map_or(powers, |(image, _)| image.as_slice());
                    let inside = self.canonical_route(presentation, base)?;
                    let moved = match (across, inside) {
                        (None, None) => None,
                        (Some(across), None) => Some(across),
                        (None, Some(inside)) => Some(inside),
                        (Some((_, first)), Some((image, second))) => Some((image, first != second)),
                    };
                    canon_counts::computed(true, moved.as_ref(), || {
                        format!("route\tp{}\t{powers:?}", presentation.0)
                    });
                    Ok(moved)
                },
            )?;
            if let Some((image, negative)) = image {
                // A sign flip of a coefficient the library already sealed: same
                // variables, degrees and sizes, so no new authentication (M5 R0 A2).
                let coefficient = if negative {
                    negate(coefficient)
                } else {
                    coefficient
                };
                return Ok((
                    crate::prof_wrap_fine!(
                        CanonKey,
                        self.engine.route_key(presentation, &image, tag)
                    )?,
                    coefficient,
                ));
            }
        }
        Ok((
            crate::prof_wrap_fine!(CanonKey, self.engine.route_key(presentation, powers, tag))?,
            coefficient,
        ))
    }

    /// Whether a Route key of `presentation` can move at all: the
    /// presentation's group or its sector's routed group is nontrivial. Both
    /// orbits are built once (per presentation, per sector), so a key whose
    /// groups are empty costs two lookups and no cache traffic.
    fn route_has_group(
        &self,
        presentation: PresentationId,
        powers: &[i64],
    ) -> Result<bool, PError> {
        if !self.presentation_orbit(presentation)?.actions.is_empty() {
            return Ok(true);
        }
        let support = self.engine.shape(presentation)?.support(powers);
        Ok(self
            .route_orbit(presentation, support)?
            .is_some_and(|orbit| !orbit.actions.is_empty()))
    }

    /// The least exact image of a Route key of `presentation` under the
    /// automorphisms of the presentation's whole line set, on any sector the
    /// census knows (the image of a sector is a sector with the same number
    /// of lines, so the key keeps its phase); `None` when the key is its own
    /// representative.
    fn canonical_in_presentation(
        &self,
        presentation: PresentationId,
        powers: &[i64],
    ) -> Result<Option<(Vec<i64>, bool)>, PError> {
        let shape = self.engine.shape(presentation)?;
        let orbit = self.presentation_orbit(presentation)?;
        if orbit.actions.is_empty() {
            return Ok(None);
        }
        let census = &self.engine.census;
        // Images stay in the key's own sector (orbitsw, scope -sector-domain): an
        // image on another subsector lands on another route / owner and stops
        // merging with the unmoved keys there (R1, T278: 13.0 instead of 5.5
        // children per Route key). RUSTRED_P_ORBIT_ACROSS=on restores the
        // pre-orbitsw choice (any sector the census knows).
        let support = shape.support(powers);
        let across = orbit_across_sectors();
        Ok(orbit.least_image(powers, self.prefer_high, |image| {
            let image_support = shape.support(image);
            if across {
                census.index_of(presentation, image_support).is_some()
            } else {
                image_support == support
            }
        }))
    }

    /// The verified automorphisms of the whole line set of `presentation`.
    fn presentation_orbit(&self, presentation: PresentationId) -> Result<&Arc<OwnerOrbit>, PError> {
        let shape = self.engine.shape(presentation)?;
        self.engine
            .presentation_orbits
            .get(presentation.0 as usize)
            .ok_or_else(|| {
                PError::MalformedLibrary(format!(
                    "presentation {} has no orbit cell",
                    presentation.0
                ))
            })?
            .get_or_init(|| {
                crate::prof!(OrbitInit);
                let source = self.library.presentation(presentation);
                if super::library::orbit_off_nodes().contains(source.family.name()) {
                    return Ok(Arc::new(OwnerOrbit::default()));
                }
                if let Some(orbit) = self
                    .library
                    .saved_orbits()
                    .and_then(|saved| saved.restore(source, shape.lines))
                {
                    return Ok(Arc::new(orbit));
                }
                owner_orbit(source, shape.lines).map(Arc::new)
            })
    }

    fn canonical_route(
        &self,
        presentation: PresentationId,
        powers: &[i64],
    ) -> Result<Option<(Vec<i64>, bool)>, PError> {
        let shape = self.engine.shape(presentation)?;
        let support = shape.support(powers);
        let Some(orbit) = self.route_orbit(presentation, support)? else {
            return Ok(None);
        };
        if orbit.actions.is_empty() {
            return Ok(None);
        }
        Ok(orbit.least_image(powers, self.prefer_high, |image| {
            shape.support(image) == support
        }))
    }

    /// The automorphisms of the routed sector `support` of `presentation`
    /// (the owner's carried over by the route), built once per sector;
    /// `None` for a sector the census does not route.
    fn route_orbit(
        &self,
        presentation: PresentationId,
        support: u64,
    ) -> Result<Option<&Arc<OwnerOrbit>>, PError> {
        let engine = self.engine;
        let Some(cell) = engine.route_orbit_cell(presentation, support) else {
            return Ok(None);
        };
        let orbit = cell.get_or_init(|| {
            crate::prof!(OrbitInit);
            if super::library::orbit_off_nodes()
                .contains(self.library.presentation(presentation).family.name())
            {
                return Ok(Arc::new(OwnerOrbit::default()));
            }
            let Ok(Sector::Routed { class, map }) =
                engine.sector(self.library, presentation, support)
            else {
                return Ok(Arc::new(OwnerOrbit::default()));
            };
            let owner = engine.owner(class)?;
            // The route must compile (and so be verified) before it is used.
            let source = self.library.presentation(presentation);
            let target = self.library.presentation(owner.presentation);
            let compiled = engine.route_cell(presentation, support).map(|route| {
                route
                    .get_or_init(|| {
                        restored_route(self.library, source, target, map, support, owner.support)
                            .unwrap_or_else(|| {
                                compile_route(source, target, map, support, owner.support)
                            })
                    })
                    .map(|_| ())
            });
            match compiled {
                Some(Ok(())) => {}
                // A route cut off by the request's budget is not a route that
                // does not compile: the error, so that no empty group is kept.
                Some(Err(error)) if super::memo::cut_off(&error) => return Err(error),
                _ => return Ok(Arc::new(OwnerOrbit::default())),
            }
            let owner_orbit = self.orbit(class)?;
            Ok(Arc::new(routed_orbit(source, support, map, owner_orbit)))
        })?;
        Ok(Some(orbit))
    }

    /// The verified automorphisms of the sector of `class`.
    fn orbit(&self, class: OwnerClassId) -> Result<&Arc<OwnerOrbit>, PError> {
        let slot = self.engine.owner(class)?;
        self.engine
            .orbits
            .get(&class)
            .ok_or_else(|| {
                PError::MalformedLibrary(format!("owner class {:016x} has no orbit cell", class.0))
            })?
            .get_or_init(|| {
                crate::prof!(OrbitInit);
                // An owner on every line of its presentation has the
                // presentation's group: search and authenticate it once.
                let lines = self.engine.shape(slot.presentation)?.lines;
                if slot.support & lines == lines {
                    return self.presentation_orbit(slot.presentation).map(Arc::clone);
                }
                let source = self.library.presentation(slot.presentation);
                if super::library::orbit_off_nodes().contains(source.family.name()) {
                    return Ok(Arc::new(OwnerOrbit::default()));
                }
                if let Some(orbit) = self
                    .library
                    .saved_orbits()
                    .and_then(|saved| saved.restore(source, slot.support))
                {
                    return Ok(Arc::new(orbit));
                }
                owner_orbit(source, slot.support).map(Arc::new)
            })
    }

    /// fwd-opt: the compiled route of sector `support` of `presentation` (as
    /// [`Self::route_step`] compiles it) and, with Route keys canonicalised,
    /// its automorphisms (as [`Self::canonical_route`] finds them).
    fn warm_route(&self, presentation: PresentationId, support: u64) {
        let engine = self.engine;
        let Ok(Sector::Routed { class, map }) = engine.sector(self.library, presentation, support)
        else {
            return;
        };
        let Ok(owner) = engine.owner(class) else {
            return;
        };
        if let Some(route) = engine.route_cell(presentation, support) {
            let source = self.library.presentation(presentation);
            let target = self.library.presentation(owner.presentation);
            let _ = route.get_or_init(|| {
                crate::prof!(RouteCompile);
                restored_route(self.library, source, target, map, support, owner.support)
                    .unwrap_or_else(|| compile_route(source, target, map, support, owner.support))
            });
        }
        if self.canonical_routes
            && let Ok(shape) = engine.shape(presentation)
        {
            // A key of the sector: its lines at power 1 (`canonical_route`
            // reads only the support of the key to find the cell).
            let powers: Vec<i64> = (0..shape.arity)
                .map(|slot| i64::from((support >> slot) & 1 == 1))
                .collect();
            if shape.support(&powers) == support {
                let _ = self.canonical_route(presentation, &powers);
            }
        }
    }

    /// The least exact image of `powers` other than itself, in the owner's
    /// order and then by powers, with its sign; `None` when the key is its own
    /// representative. Images the owner cannot order, or off its support, are
    /// not used.
    fn canonical_powers(
        &self,
        class: OwnerClassId,
        powers: &[i64],
    ) -> Result<Option<(Vec<i64>, bool)>, PError> {
        let orbit = self.orbit(class)?;
        if orbit.actions.is_empty() {
            return Ok(None);
        }
        let slot = self.engine.owner(class)?;
        let shape = self.engine.shape(slot.presentation)?;
        // The default order key (every lane but Custom; Triangle owners weigh
        // their role slots) is a symmetric function of the powers, so every
        // image ties with the key and only the powers decide.
        let spec = &self.owner(class)?.spec;
        // Diamond and Scheme owners (M5 B1, A1) have their own order keys, not
        // symmetric under the automorphisms: they take the order-key path.
        if !matches!(
            spec.lane,
            OwnerLane::Custom | OwnerLane::Diamond | OwnerLane::Scheme | OwnerLane::Triangle
        ) && !matches!(spec.roles, LaneRoles::Triangle(_))
        {
            return Ok(orbit.least_image(powers, self.prefer_high, |image| {
                shape.support(image) == slot.support
            }));
        }
        let mut images: BTreeMap<Vec<i64>, bool> = BTreeMap::new();
        for action in &orbit.actions {
            if let Some((image, negative)) = OwnerOrbit::image(action, powers)
                && image.as_slice() != powers
            {
                images.entry(image).or_insert(negative);
            }
        }
        if images.is_empty() {
            return Ok(None);
        }
        let owner = self.owner(class)?;
        let context = self.context(owner);
        let order = |powers: &[i64]| match owner.program(self.library) {
            Ok(OwnerProgram::Lane(lane)) => lane.order_key(&context, powers).ok(),
            Ok(OwnerProgram::Missing { .. }) => default_order_key(&owner.spec, powers).ok(),
            Err(_) => None,
        };
        let Some(mut best_order) = order(powers) else {
            return Ok(None);
        };
        // A boxed owner's key moves only onto an image in its certified key
        // set (T266-STUDY 7.1: the least image of 334,249 moved keys lies
        // outside it, where the table does not serve).
        let certified = |image: &[i64]| match owner.program(self.library) {
            Ok(OwnerProgram::Lane(lane)) => lane.certified_contains(image),
            _ => None,
        };
        let mut best: Option<(Vec<i64>, bool)> = None;
        for (image, negative) in images {
            if shape.support(&image) != slot.support || certified(&image) == Some(false) {
                continue;
            }
            let Some(image_order) = order(&image) else {
                continue;
            };
            let below = match image_order.cmp(&best_order) {
                std::cmp::Ordering::Less => true,
                std::cmp::Ordering::Greater => false,
                std::cmp::Ordering::Equal => {
                    let bound = best.as_ref().map_or(powers, |(b, _)| b.as_slice());
                    if self.prefer_high {
                        image.as_slice() > bound
                    } else {
                        image.as_slice() < bound
                    }
                }
            };
            if below {
                best_order = image_order;
                best = Some((image, negative));
            }
        }
        Ok(best)
    }

    /// The Apply key of `child`: its sector must be an owner sector.
    fn apply_child(&self, child: &PChild) -> Result<(PKey, Coefficient), PError> {
        let support = self
            .engine
            .shape(child.presentation)?
            .support(&child.powers);
        let class = self
            .engine
            .owner_sectors
            .get(&(child.presentation, support))
            .ok_or_else(|| {
                PError::MalformedLibrary(format!(
                    "an Apply child on sector {support:#x} of presentation {}, no owner",
                    child.presentation.0
                ))
            })?;
        self.apply_key(*class, &child.powers, &child.tag, child.coefficient.clone())
    }

    fn keep_canonical_child(
        &self,
        child: &PKey,
        coefficient: &Coefficient,
    ) -> Result<bool, PError> {
        crate::prof_fine!(CanonZero);
        let Some(counters) = self.zero_pruning else {
            return Ok(true);
        };
        if coefficient.is_zero() {
            return Ok(true); // The existing merge erases literal zero weights.
        }
        self.keep_canonical_key(child, counters)
    }

    /// vk5l-physrun: zero pruning of a routed child before its
    /// canonicalisation. The census sector of the child's raw powers decides:
    /// a presentation automorphism maps a sector onto an isomorphic one, so
    /// the canonical image lies in a zero sector exactly when the raw sector
    /// is one. Only a census verdict `Zero` prunes (a gap, an owner or a
    /// routed sector go through the canonical check as before). The counters
    /// of [`Self::keep_canonical_key`] are kept as if it had pruned the child.
    /// `RUSTRED_P_RAW_ZERO=off` disables it.
    fn raw_known_zero(&self, presentation: PresentationId, support: u64) -> bool {
        let Some(counters) = self.zero_pruning else {
            return false;
        };
        if !raw_zero_enabled()
            || !matches!(
                self.engine.sector(self.library, presentation, support),
                Ok(Sector::Zero)
            )
        {
            return false;
        }
        counters.candidate(true);
        true
    }

    /// `keep_canonical_child` of a child with a nonzero weight (fwd-opt).
    fn keep_canonical_key(
        &self,
        child: &PKey,
        counters: &ZeroPruningCounters,
    ) -> Result<bool, PError> {
        let PKey::Route { presentation, view } = child else {
            counters.candidate(false);
            return Ok(true);
        };
        let mut slots = ViewSlots::new();
        view.slots_into(&mut slots);
        let (powers, _) = self.engine.split(*presentation, &slots)?;
        let support = self.engine.shape(*presentation)?.support(powers);
        // Use exactly the existing census authority. In particular, a gap
        // propagates its error and is never inferred to be a zero sector.
        if matches!(
            self.engine.sector(self.library, *presentation, support)?,
            Sector::Zero
        ) {
            counters.candidate(true);
            return Ok(false);
        }
        counters.candidate(false);
        Ok(true)
    }

    #[allow(clippy::mutable_key_type)]
    fn ordered_step(&self, output: PStepOut) -> Result<OrderedStep<PKey>, PError> {
        crate::prof!(ChildAssembly);
        let context = self.library.coefficient_context();
        let mut step = OrderedStep::default();
        let mut pairs: Vec<(PKey, Coefficient)> = Vec::with_capacity(output.children.len());
        for child in output.children {
            if !context.contains(&child.coefficient) {
                return Err(PError::ContextMismatch);
            }
            let arity = self.engine.shape(child.presentation)?.arity;
            if child.powers.len() != arity {
                return Err(PError::MalformedLibrary(format!(
                    "a child of presentation {} has {} powers, not {arity}",
                    child.presentation.0,
                    child.powers.len()
                )));
            }
            if target_pruning_on() {
                let kept = match child.stage {
                    PStage::Route => self.engine.target_kept_sector(
                        self.library,
                        child.presentation,
                        &child.powers,
                    )?,
                    PStage::Apply => true, // checked on the key below
                };
                if !kept {
                    TARGET_PRUNED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    super::step_memo::put_powers(child.powers);
                    continue;
                }
            }
            let (key, coefficient) = match child.stage {
                PStage::Route => self.route_child(
                    child.presentation,
                    &child.powers,
                    &child.tag,
                    child.coefficient,
                )?,
                PStage::Apply => self.apply_child(&child)?,
            };
            if let (Some(keep), PKey::Apply { class, .. }) = (TARGET_KEEP.get(), &key)
                && !keep.contains(&class.0)
            {
                TARGET_PRUNED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                super::step_memo::put_powers(child.powers);
                continue;
            }
            if self.keep_canonical_child(&key, &coefficient)? {
                pairs.push((key, coefficient));
            }
            super::step_memo::put_powers(child.powers);
        }
        if let Some((presentation, tag, children)) = light::take_pending() {
            // fwd-opt light Insertion children: canonicalised by handle; a key
            // met twice (or also among the materialised children) is
            // materialised and summed, the others stay light.
            let mut light_pairs: Vec<(PKey, u64)> = Vec::with_capacity(children.len());
            for (powers, handle) in children {
                if !self
                    .engine
                    .target_kept_sector(self.library, presentation, &powers)?
                {
                    TARGET_PRUNED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    super::step_memo::put_powers(powers);
                    continue;
                }
                let (key, negative) =
                    self.route_child_with(presentation, &powers, &tag, false, |b| !b)?;
                super::step_memo::put_powers(powers);
                let keep = match self.zero_pruning {
                    Some(counters) => self.keep_canonical_key(&key, counters)?,
                    None => true,
                };
                if keep {
                    light_pairs.push((
                        key,
                        if negative {
                            light::flip(handle)
                        } else {
                            handle
                        },
                    ));
                }
            }
            light_pairs.sort_by(|a, b| a.0.cmp(&b.0));
            let materialised: std::collections::HashSet<&PKey> =
                pairs.iter().map(|(key, _)| key).collect();
            let mut single = Vec::with_capacity(light_pairs.len());
            let mut repeated: Vec<(PKey, Coefficient)> = Vec::new();
            let mut at = 0;
            while at < light_pairs.len() {
                let end = at
                    + light_pairs[at..]
                        .iter()
                        .take_while(|(key, _)| *key == light_pairs[at].0)
                        .count();
                if end - at == 1 && !materialised.contains(&light_pairs[at].0) {
                    single.push(light_pairs[at].clone());
                } else {
                    for (key, handle) in &light_pairs[at..end] {
                        let value =
                            OrderedStepper::light_value(self, *handle).ok_or_else(|| {
                                PError::Contract(
                                    "a light handle names no memo coefficient".to_owned(),
                                )
                            })?;
                        repeated.push((key.clone(), value));
                    }
                }
                at = end;
            }
            drop(materialised);
            pairs.extend(repeated);
            light::put(single);
        }
        step.terms = merge_all(context, &self.limits, pairs)?;
        for (terminal, tag, coefficient) in output.terminals {
            if !context.contains(&coefficient) {
                return Err(PError::ContextMismatch);
            }
            if terminal.0 as usize >= self.library.terminal_limit() {
                return Err(PError::MalformedLibrary(format!(
                    "a step emits the unknown terminal {}",
                    terminal.0
                )));
            }
            let key = self.engine.terminal_key(terminal, &tag)?;
            merge(context, &self.limits, &mut step.terminals, key, coefficient)?;
        }
        for condition in output.conditions {
            if !context.contains(&condition) {
                return Err(PError::ContextMismatch);
            }
            if condition.is_zero() {
                return Err(PError::Contract(
                    "a step emits a nonzero condition that is identically zero".to_owned(),
                ));
            }
            if !step.nonzero_conditions.contains(&condition) {
                step.nonzero_conditions.push(condition);
            }
        }
        Ok(step)
    }

    /// vk5l WP2: `key` as an outside key of a boxed node whose program is
    /// built (an Apply key outside its certified set), else `None`.
    fn outside_of(&self, key: &PKey) -> Option<super::library::POutsideKey> {
        let PKey::Apply { class, view } = key else {
            return None;
        };
        let owner = self.library.owner(*class)?;
        if owner.spec.lane != OwnerLane::Custom {
            return None;
        }
        let OwnerProgram::Lane(lane) = owner.loaded_program()? else {
            return None;
        };
        // (a lazy program forwards its box record, not its node name; never
        // build a program here: a cache hit needs none)
        let record = lane.boxed_record_if_known()?;
        let node = record.node.as_str();
        let slot = self.engine.owner(*class).ok()?;
        let slots = view.slots();
        let (powers, _) = self.engine.split(slot.presentation, &slots).ok()?;
        (lane.box_contains(powers) == Some(false)).then(|| super::library::POutsideKey {
            node: node.to_owned(),
            presentation: slot.presentation,
            powers: powers.to_vec(),
        })
    }

    /// vk5l WP2: the refusal of `key` when it lands on a boxed Custom owner
    /// outside its certified set and that node's policy refuses (the owner's
    /// program is built for the check: its keys follow anyway).
    fn early_refusal(&self, key: &PKey) -> Option<PError> {
        let PKey::Apply { class, view } = key else {
            return None;
        };
        let owner = self.library.owner(*class)?;
        if owner.spec.lane != OwnerLane::Custom {
            return None;
        }
        let OwnerProgram::Lane(lane) = owner.program(self.library).ok()? else {
            return None;
        };
        let record = lane.boxed_record()?;
        if super::recipes::outside_policy_of(&record.node) != super::recipes::POutsidePolicy::Refuse
        {
            return None;
        }
        let slot = self.engine.owner(*class).ok()?;
        let slots = view.slots();
        let (powers, _) = self.engine.split(slot.presentation, &slots).ok()?;
        if lane.box_contains(powers) != Some(false) {
            return None;
        }
        let key = IntegralKey::try_new(powers.iter().copied()).ok()?;
        let violated = record.violation(powers).map(Box::new);
        Some(match lane.certified_keys() {
            Some(certified_keys) => PError::OutsideCertifiedSet {
                class: *class,
                violated,
                key,
                node: record.node.clone(),
                definition: record.describe(),
                certified_keys,
                request: None,
            },
            // a box-only node: its box is the domain
            None => PError::OutsideBox {
                class: *class,
                key,
                node: record.node.clone(),
                definition: record.describe(),
                violated,
                request: None,
            },
        })
    }

    fn shard(&self, key: &PKey) -> Option<OrderedStepShard> {
        // vk5l WP2: a step outside a certified set is never recorded nor
        // replayed, so every request that meets it steps (and reports) it.
        if self.outside_of(key).is_some() {
            return None;
        }
        let (stage, t, class) = match key {
            // eng-stage: a staged step emits Stage keys, which no record
            // encodes: neither recorded nor looked up.
            PKey::Stage { .. } => return None,
            PKey::Route { presentation, view }
                if self.staged && self.takes_stages(*presentation, view) =>
            {
                return None;
            }
            PKey::Route { presentation, view } => (
                OrderedStepStage::Route,
                self.route_t(*presentation, view).ok()?,
                u64::from(presentation.0),
            ),
            PKey::Apply { class, .. } => (
                OrderedStepStage::Apply,
                self.engine.owner(*class).ok()?.t,
                class.0,
            ),
        };
        Some(OrderedStepShard {
            stage,
            support: u16::try_from(t).ok()?,
            class,
        })
    }

    /// The key of a recorded identity of this program.
    fn recorded_key(&self, stage: NodeStage, view: IntegralKey) -> Result<PKey, PError> {
        let arity = |presentation| {
            self.engine
                .split(presentation, view.powers())
                .map_err(|_| failure("a recorded identity is not a key of this library"))
        };
        match stage {
            NodeStage::ClassRoute(class) => {
                let presentation = u32::try_from(class)
                    .ok()
                    .filter(|&id| (id as usize) < self.engine.shapes.len())
                    .map(PresentationId)
                    .ok_or_else(|| failure("a recorded Route identity names no presentation"))?;
                arity(presentation)?;
                Ok(PKey::Route {
                    presentation,
                    view: PView::from_integral(view),
                })
            }
            NodeStage::ClassApply(class) => {
                let class = OwnerClassId(class);
                let slot = self
                    .engine
                    .owners
                    .get(&class)
                    .ok_or_else(|| failure("a recorded Apply identity names no owner"))?;
                arity(slot.presentation)?;
                Ok(PKey::Apply {
                    class,
                    view: PView::from_integral(view),
                })
            }
            NodeStage::Integral | NodeStage::Route | NodeStage::Apply(_) => {
                Err(failure("a recorded identity is not a p-library identity").into())
            }
        }
    }
}

impl OrderedStepper for PStepper<'_> {
    type Key = PKey;
    type Priority = PPriority;
    type Error = PError;
    type Account = PAccount;

    /// memlow1: the worker's thread-local step caches (as
    /// `release_step_caches` drops the calling thread's) and its handle on
    /// the shared step memo.
    fn release_worker(&self) {
        super::step_memo::release_thread_pools();
        super::step_memo::drop_shared_handle();
        super::insertion::release_prepared();
        canon_cache::release();
        order_cache::release();
    }

    fn position(&self, key: &PKey) -> Result<OrderedPosition<PPriority>, PError> {
        Ok(OrderedPosition {
            phase: self.phase(key)?,
            priority: self.priority(key)?,
        })
    }

    fn step(&self, key: &PKey) -> (Result<OrderedStep<PKey>, PError>, PAccount) {
        light::clear();
        drop(light::take_pending());
        let started = self.census.on.then(std::time::Instant::now);
        let (result, mut account) = match key {
            PKey::Route { presentation, view } => {
                (self.route_step(*presentation, view), PAccount::default())
            }
            PKey::Stage { cell, view } => (self.stage_step(*cell, view), PAccount::default()),
            PKey::Apply { class, view } => {
                if self.census.on {
                    super::custom::take_rule_hit();
                    super::scheme::take_scheme_rule_hit();
                }
                let result = self.apply_step(*class, view);
                let account = PAccount {
                    rule_applications: usize::from(result.is_ok()),
                    census: None,
                };
                (result, account)
            }
        };
        // vk5l WP2: under a Refuse policy a key outside a boxed node's
        // certified set is refused as soon as a step produces it (before the
        // rest of the request is reduced), not when it is stepped.
        // (a Retain request keeps such a key as a named residual at its own
        // step instead)
        if let Ok(step) = &result
            && !self.retain
            && super::recipes::refuse_policy_anywhere()
            && let Some(error) = step
                .terms
                .keys()
                .find_map(|child| self.early_refusal(child))
        {
            EARLY_REFUSALS.fetch_add(1, AtomicOrdering::Relaxed);
            return (Err(error), account);
        }
        if let (Some(started), Ok(step)) = (started, &result) {
            let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let mut record = self.census_record(key, step, nanos);
            if matches!(key, PKey::Apply { .. }) {
                record.rule = super::custom::take_rule_hit();
                record.scheme_rule = super::scheme::take_scheme_rule_hit();
            }
            account.census = Some(Box::new(record));
        }
        (result, account)
    }

    fn later_phase(&self, parent: &PKey, child: &PKey) -> bool {
        matches!(
            (self.phase(parent), self.phase(child)),
            (Ok(parent), Ok(child)) if child > parent
        )
    }

    fn set_light(&self, on: bool) {
        // Light children only without the census (its step records count
        // the terms of the step).
        // Never on a thread whose shared memo could change under the request
        // (memo-audit class A-light): only counted requests, or the calling
        // thread of a one-thread request (its own memo, local handles).
        light::set(on && !self.census.on && (self.counted || super::step_memo::single_thread()));
    }

    fn take_light(&self) -> Vec<(PKey, u64)> {
        if light::enabled() {
            light::take()
        } else {
            Vec::new()
        }
    }

    fn light_value(&self, handle: u64) -> Option<Coefficient> {
        let (index, negative) = light::split(handle);
        let value = if light::is_stage(handle) {
            // eng-stage: the engine's stage coefficient table (append-only).
            self.engine.stage_coefficient(index)
        } else if light::is_local(handle) {
            // lane bytebound: a handle of an earlier memo generation names
            // nothing (the invariant error of the caller), never a value of
            // the new coefficient table.
            if light::generation(handle) != super::step_memo::generation() {
                return None;
            }
            super::step_memo::local_value(index)
        } else {
            debug_assert!(
                self.counted,
                "a shared light handle outside a counted request (its memo may be replaced)"
            );
            super::step_memo::shared_value(index)
        };
        value.map(|value| if negative { -value } else { value })
    }

    fn warm_count(&self) -> usize {
        self.warm.len()
    }

    fn warm(&self, index: usize) {
        // Errors are kept in the cells, exactly as a step would keep them,
        // and surface only in a step that needs the cell.
        match self.warm.get(index) {
            Some(&WarmTask::Program(class)) => {
                if let Ok(owner) = self.owner(class) {
                    let _ = owner.program(self.library);
                }
            }
            Some(&WarmTask::OwnerOrbit(class)) => {
                let _ = self.orbit(class);
            }
            Some(&WarmTask::Route(presentation, support)) => {
                self.warm_route(presentation, support);
            }
            Some(&WarmTask::PresentationOrbit(presentation)) => {
                let _ = self.presentation_orbit(presentation);
            }
            None => {}
        }
    }
}

/// vk5l WP2: refusals made when a step produced an outside key (tests).
static EARLY_REFUSALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// vk5l WP2: how many requests were refused early (an outside key produced
/// by a step under a Refuse policy) in this process.
pub fn early_outside_refusals() -> u64 {
    EARLY_REFUSALS.load(AtomicOrdering::Relaxed)
}

/// The adapter of one request.
struct PKernel<'l, 'r> {
    stepper: PStepper<'l>,
    inspector: Option<&'r mut dyn PInspector>,
    /// vk5l WP2: keys of boxed nodes outside their certified sets, met so far.
    outside: BTreeSet<super::library::POutsideKey>,
    /// helper-vh2: `Some` when the caller (`PLibrary::reduce_tadic`) reads
    /// t-adic series; `Some(Some(loops))` when it maps the terminals onto the
    /// masters (the targets are then raised by the poles of the basis rows).
    tadic: Option<Option<u8>>,
    /// helper-vh2 B3: seeds and weight vectors of the one recording.
    tadic_variants: Option<crate::reduction::TadicVariants>,
    /// eng-stage: `RUSTRED_P_PHASE_STATS=1` lines (`None`: off).
    phase_stats: Option<PhaseStats>,
    /// memlow1 (review SF-5): this request counts on its library's programs
    /// until its forward pass ends.
    active: Option<super::payload_cache::ActiveRequest>,
    /// memlow1: the forward pass of this request ends with the forward-end
    /// release of the unheld programs ([`ends_with_forward_release`]); only
    /// such a request releases programs by phase.
    forward_end_release: bool,
    /// walk1 (batch-5 WK-1b): the owner mark of the running Apply phase.
    owner_mark: OwnerMark,
    /// walk1 (batch-5 WK-1b): the releases at owner changes of the phase.
    owner_releases: OwnerReleases,
}

/// memlow1: whether the forward pass of a request with this arithmetic ends
/// with `forward_finished`, which releases every unheld lazy program: every
/// arithmetic but the exact one (`run_modular`, `journal::run`). An exact
/// request keeps its programs for the next request of the process, so the
/// release by phase would make that request rebuild them.
fn ends_with_forward_release(arithmetic: &OrderedWeightArithmetic) -> bool {
    !matches!(arithmetic, OrderedWeightArithmetic::Exact)
}

impl PKernel<'_, '_> {
    /// vk5l WP2: note `key` when it is outside a boxed node's certified set.
    fn note_outside(&mut self, key: &PKey) {
        if let Some(outside) = self.stepper.outside_of(key) {
            self.outside.insert(outside);
        }
    }

    /// The path census of the request, when it is on.
    fn census(&mut self) -> Option<&mut PPathCensus> {
        if !self.stepper.census.on {
            return None;
        }
        self.inspector
            .as_deref_mut()
            .and_then(PInspector::path_census)
    }

    fn account(
        &mut self,
        account: PAccount,
        request: &mut ReductionRequest,
        work: &mut ReductionStatistics,
    ) -> Result<(), PError> {
        if let Some(record) = account.census {
            let class = (record.key.1 == 1).then_some(record.key.2);
            let stepper = self.stepper;
            if let Some(census) = self.census() {
                if let Some(class) = class
                    && !census.owners.contains_key(&class)
                    && let Some(owner) = stepper.census_owner(class)
                {
                    census.owners.insert(class, owner);
                }
                census.stepped(*record);
            }
        }
        let limits = self.stepper.limits;
        request.record_rule_applications(
            account.rule_applications,
            limits.diagnostic_limit(limits.max_rule_applications),
        )?;
        work.record_rule_applications(account.rule_applications);
        Ok(())
    }
}

impl OrderedKernel for PKernel<'_, '_> {
    /// 12d2: the library's step identity (versions, ordering, orbit and zero
    /// pruning settings) and the target selection.
    fn resume_identity(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"p-library:");
        out.extend_from_slice(self.stepper.library.step_identity().as_bytes());
        out.push(0);
        self.resume_selection(out);
    }
    fn resume_selection(&self, out: &mut Vec<u8>) {
        if let Some(keep) = TARGET_KEEP.get() {
            let mut classes: Vec<u64> = keep.iter().copied().collect();
            classes.sort_unstable();
            out.extend_from_slice(b"target-keep:");
            for class in classes {
                out.extend_from_slice(&class.to_le_bytes());
            }
        }
    }
    /// eng-stage: a staged Route phase holds Stage keys, which a state cannot
    /// store: no state is saved inside it.
    fn inphase_save_refusal(&self, phase: usize) -> Option<String> {
        (self.stepper.staged && phase.is_multiple_of(2)).then(|| {
            format!(
                "Route phase {phase} runs staged (RUSTRED_P_ROUTE_STAGED) and its partially substituted keys have no \
                 saved form; the last saved state is kept and a restart from it redoes this phase"
            )
        })
    }
    /// vk5l-physrun resume state: a pending key from its compact form.
    fn tail_key(&self, encoded: &[u8]) -> Option<PKey> {
        let (stage, integral) =
            crate::reduction::ordered_reduction::step_cache::codec::decode_node(encoded).ok()?;
        self.stepper.recorded_key(stage, integral).ok()
    }

    type Key = PKey;
    type Priority = PPriority;
    type Error = PError;

    fn context(&self) -> &CoefficientContext {
        self.stepper.library.coefficient_context()
    }

    fn limits(&self) -> ReductionLimits {
        self.stepper.limits
    }

    fn phase_count(&self) -> usize {
        self.stepper.engine.phases.count()
    }

    fn position(&mut self, key: &PKey) -> Result<OrderedPosition<PPriority>, PError> {
        OrderedStepper::position(&self.stepper, key)
    }

    fn step(
        &mut self,
        key: &PKey,
        request: &mut ReductionRequest,
        work: &mut ReductionStatistics,
    ) -> Result<OrderedStep<PKey>, PError> {
        self.memos_at_owner_change(key);
        let (result, account) = OrderedStepper::step(&self.stepper, key);
        self.account(account, request, work)?;
        if result.is_ok() {
            self.note_outside(key);
        }
        result
    }

    fn set_light(&mut self, on: bool) {
        OrderedStepper::set_light(&self.stepper, on);
    }

    fn take_light(&mut self) -> Vec<(PKey, u64)> {
        OrderedStepper::take_light(&self.stepper)
    }

    fn light_value(&self, handle: u64) -> Option<Coefficient> {
        OrderedStepper::light_value(&self.stepper, handle)
    }

    fn key_heap_bytes(key: &PKey) -> usize {
        match key {
            PKey::Route { view, .. } | PKey::Apply { view, .. } | PKey::Stage { view, .. } => {
                view.packed.heap_bytes()
            }
        }
    }

    fn priority_heap_bytes(priority: &PPriority) -> [usize; 2] {
        priority.order.heap_bytes()
    }

    /// eng-mem: the compact form of a packed pending key straight from the
    /// packed form (no unpack, no `IntegralKey`): exactly what
    /// [`OrderedKernel::tail_encode`] writes for the unpacked key.
    fn tail_encode_stored(key: StoredKey<'_, PKey>, out: &mut Vec<u8>) -> bool {
        match key {
            StoredKey::Key(key) => Self::tail_encode(key, out),
            // eng-stage: a Stage key has no compact form (a state holding one
            // is declined, never written with a Route header).
            StoredKey::Packed(packed) if packed.is_stage() => false,
            StoredKey::Packed(packed) => {
                let start = out.len();
                crate::reduction::ordered_reduction::step_cache::codec::encode_class_header(
                    packed.view.tag(),
                    packed.id,
                    out,
                );
                if packed.view.encode_i8_into(out) {
                    true
                } else {
                    out.truncate(start);
                    false
                }
            }
        }
    }

    fn key_view(key: &PKey) -> Option<(OrderedKeyStage<'_>, &IntegralKey)> {
        Some(match key {
            PKey::Route { presentation, view } => (
                OrderedKeyStage::ClassRoute {
                    class: u64::from(presentation.0),
                },
                view.integral(),
            ),
            PKey::Apply { class, view } => (
                OrderedKeyStage::ClassApply { class: class.0 },
                view.integral(),
            ),
            // eng-stage: no public view (never recorded nor saved).
            PKey::Stage { .. } => return None,
        })
    }

    /// The drivers observe each popped key twice, before its step and after
    /// it (`processed_keys` then counts it); the census counts the second.
    fn observe(
        &mut self,
        progress: &CandidateOrderedReductionProgress,
        current: Option<&PKey>,
    ) -> Result<(), PError> {
        // chunk1: the memory bound of a chunked call, checked in the walk
        // (every scheduler pops through here); one thread-local read when no
        // chunk is armed.
        if progress
            .processed_keys
            .is_multiple_of(super::chunking::WALK_CHECK_KEYS)
            && super::chunking::armed_here()
        {
            symbolica::utils::resources::checkpoint().map_err(ReductionError::from)?;
        }
        if let Some(stats) = &mut self.phase_stats
            && current.is_some()
            && progress.processed_keys.is_multiple_of(1 << 20)
            && progress.processed_keys != stats.printed
            && stats.started.is_some()
        {
            stats.printed = progress.processed_keys;
            let support = self.stepper.engine.phases.describe(stats.phase).support;
            stats.line("in", progress, support);
        }
        if !self.stepper.census.on {
            return Ok(());
        }
        let Some(key) = current else {
            return Ok(());
        };
        let processed = progress.processed_keys as u64;
        if self
            .census()
            .is_none_or(|census| processed != census.popped + 1)
        {
            return Ok(());
        }
        let phase = self.stepper.phase(key)?;
        let (kind, id) = PStepper::census_id(key);
        let hash = PStepper::census_hash(key);
        match self.census() {
            Some(census) => census.popped(phase, kind, id, hash),
            None => Ok(()),
        }
    }

    fn accepts_tadic(&self) -> bool {
        self.tadic.is_some()
    }

    /// helper-vh2: `order` minus the lowest valuation at `d0` of the exact
    /// multipliers `PLibrary::reduce_tadic` applies to the terminal.
    fn tadic_targets(
        &self,
        terminals: &[IntegralKey],
        options: &crate::reduction::TadicOptions,
    ) -> Result<Vec<i32>, PError> {
        let loops = self.tadic.flatten();
        let library = self.stepper.library;
        terminals
            .iter()
            .map(|key| {
                let (terminal, tag) = self
                    .stepper
                    .engine
                    .decode_terminal(key, library.terminal_limit())?;
                let lowest = library.tadic_row_valuation(loops, terminal, &tag, options.d0)?;
                Ok(options.order - lowest)
            })
            .collect()
    }

    fn tadic_variants(&self) -> Option<crate::reduction::TadicVariants> {
        self.tadic_variants.clone()
    }

    /// p5l-library-3: the Custom programs of lazy payloads are not used by
    /// the replay; release them (5L: up to the program budget, 32 GB).
    fn forward_finished(&mut self) {
        // memlow1 (review SF-5): this request no longer needs programs.
        self.active = None;
        // lane bytebound: the memo byte counters (RUSTRED_P_CACHE_REPORT=1).
        super::cache_budget::forward_finished();
        if let Some(budget) = self.stepper.library.program_budget() {
            budget.release_unheld();
        }
        // memint1 (batch 5): the line is opt-in (`RUSTRED_P_PHASE_STATS=1`): a
        // line on every request blocks the request once nobody reads a piped
        // stderr. Batch 6: the report itself runs whenever canonicalisation is
        // on, because it is the only flush of `RUSTRED_P_CANON_DUMP` (batch 5
        // gated it too, and the dump lost its buffered tail).
        if self.stepper.canonical {
            let (apply, apply_moved, route, route_moved) = canon_counts::report();
            if stage_stats::enabled() {
                eprintln!(
                    "rustred orbit canonicalisation (process totals): apply {apply} computed / {apply_moved} moved, \
                     route {route} computed / {route_moved} moved"
                );
            }
        }
        // stale memory: no step follows the forward pass of this request; its
        // step caches go before the replay (T241: ~5 GiB at record end).
        self.release_step_caches();
        #[cfg(test)]
        FORWARD_LOG.with(|log| log.borrow_mut().push(("finished", self.stepper.counted)));
        #[cfg(test)]
        {
            // memlow1 (should-fix 1): the release point before review fix 1 on
            // request, then the captured light handles resolved now, as a stray
            // speculative window of the pipelined source would resolve them.
            use crate::reduction::light_capture;
            if light_capture::old_release_point() {
                self.stepper.counted = super::step_memo::forward_finished(self.stepper.counted);
            }
            let (mut ok, mut failed) = (0, 0);
            for handle in light_capture::to_resolve() {
                let stepper = &self.stepper;
                let resolved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    OrderedStepper::light_value(stepper, handle).is_some()
                }));
                if resolved.unwrap_or(false) {
                    ok += 1;
                } else {
                    failed += 1;
                }
            }
            light_capture::resolved(ok, failed);
        }
    }

    /// memlow1 (review fix 1): every step task of the forward pass has joined
    /// (journaled pass, or steps on the calling thread): a multi-thread request
    /// stops using the shared step memo here, not at its end (its workers
    /// dropped their handles with `release_worker`), so the memo goes before
    /// the replay unless another request of the process still uses it. On the
    /// pipelined and prefetched sources this is not called: speculative steps
    /// may still resolve light handles through the memo, so the request counts
    /// until `end`.
    fn forward_joined(&mut self) {
        self.stepper.counted = super::step_memo::forward_finished(self.stepper.counted);
        #[cfg(test)]
        FORWARD_LOG.with(|log| log.borrow_mut().push(("joined", self.stepper.counted)));
        // memlow1 (opt-in): the kernel memos too, now that no step memo pins
        // their tables and no step runs.
        if super::cache_budget::release_kernel_memos_requested() {
            let (entries, bytes) = super::cache_budget::release_kernel_memos();
            eprintln!(
                "rustred kernel memos released at the end of the forward pass: {entries} entries, {:.3} GB",
                bytes as f64 / 1e9
            );
        }
    }

    fn release_step_caches(&mut self) -> usize {
        let memo = super::step_memo::counters()[6] as usize;
        super::step_memo::release_thread_pools();
        super::insertion::release_prepared();
        super::custom::release_zero_certificate_cache();
        canon_cache::release();
        order_cache::release();
        memo
    }

    fn inspect_phase(&mut self, event: OrderedPhaseEvent<'_>) -> Result<(), PError> {
        if event.boundary == OrderedPhaseBoundary::Finished {
            self.programs_at_phase_end(event.phase);
        }
        if let Some(stats) = &mut self.phase_stats {
            if event.boundary == OrderedPhaseBoundary::Started {
                stats.start(event.phase, &event.progress);
            } else {
                let support = self.stepper.engine.phases.describe(event.phase).support;
                stats.line("end", &event.progress, support);
            }
        }
        if self.stepper.census.on {
            let stepper = self.stepper;
            let started = event.boundary == OrderedPhaseBoundary::Started;
            let inflow = started.then(|| stepper.census_inflow(&event));
            if let Some(census) = self.census() {
                census.phase_boundary(event.phase, started, event.progress);
                if let Some((inflow, profile, later)) = inflow {
                    census.phase_inflow(event.phase, inflow, profile, later);
                }
            }
        }
        let Some(inspector) = self.inspector.as_deref_mut() else {
            return Ok(());
        };
        let descriptor = self.stepper.engine.phases.describe(event.phase);
        inspector.inspect(&event.with_descriptor(descriptor))
    }
}

impl PKernel<'_, '_> {
    /// memlow1: at the end of phase Apply(t) (reported on the calling thread
    /// once every step of the phase is done) the lazy programs of owners with
    /// t lines or more are dead for the rest of this forward pass: the later
    /// phases are Route(t') / Apply(t') of t' < t, whose steps (and the
    /// priorities of their children) use only owners of t' lines; a program
    /// used anyway is built again. They are released there by default
    /// (`RUSTRED_P_RELEASE_PROGRAMS_BY_PHASE=0|off|false`: not), except while
    /// another request of the process is in its forward pass on the same
    /// library (review SF-5: requests side by side would rebuild them), and
    /// except on a request without the forward-end release (exact arithmetic:
    /// its programs stay for the next request of the process); so a release
    /// here only comes early for what the request releases at its end anyway.
    /// `RUSTRED_P_CACHE_REPORT=1` prints the resident lazy programs at every
    /// phase end.
    fn programs_at_phase_end(&mut self, phase: usize) {
        let release = release_programs_by_phase();
        let report = super::cache_budget::report_requested();
        let memos = release_memos_by_phase();
        if !release && !report && !memos {
            return;
        }
        let library = self.stepper.library;
        let Some(budget) = library.program_budget() else {
            self.memos_at_phase_end(phase, memos, report, false);
            return;
        };
        let lines = self
            .stepper
            .engine
            .phases
            .describe(phase)
            .support
            .unwrap_or(0);
        let apply = !phase.is_multiple_of(2);
        let (mut released, mut bytes) = (0usize, 0u64);
        // memlow1 (review SF-5): another request of the process in its forward
        // pass may still need these programs: release nothing then.
        let shared = budget.active_requests() > 1;
        if release && apply && !shared && self.forward_end_release {
            for (class, slot) in &self.stepper.engine.owners {
                if slot.t < lines {
                    continue;
                }
                if let Some(super::library::OwnerProgram::Lane(step)) = library
                    .owner(*class)
                    .and_then(|owner| owner.loaded_program())
                {
                    let freed = step.release_program();
                    if freed > 0 {
                        released += 1;
                        bytes += freed;
                    }
                }
            }
        }
        if report {
            let stats = budget.stats();
            eprintln!(
                "rustred programs at the end of phase {phase} ({} {lines} lines): resident {} lazy programs, {:.3} GB \
                 (nominal); released here {released} programs / {:.3} GB{}; builds {} rebuilds {}",
                if apply { "Apply" } else { "Route" },
                budget.resident_programs(),
                stats.resident_bytes as f64 / 1e9,
                bytes as f64 / 1e9,
                if !(release && apply) {
                    ""
                } else if !self.forward_end_release {
                    " (skipped: exact arithmetic keeps programs for the next request)"
                } else if shared {
                    " (skipped: other requests active)"
                } else {
                    ""
                },
                stats.builds,
                stats.rebuilds,
            );
        }
        self.memos_at_phase_end(phase, memos, report, shared);
    }

    /// walk1 (batch-5 WK-1b): at an owner change inside an Apply phase
    /// ([`OwnerMark`]), lever A's release of [`Self::memos_at_phase_end`]
    /// comes at the end of each owner instead of the phase's: the step memos'
    /// Insertion entries, then every kernel-memo slot nothing else holds
    /// (numerator tables, bubble ratios, carpet weights; a finished owner's
    /// are never asked for again). Value-neutral, as lever A and lever B's
    /// sweeps and flushes in the middle of a phase: a step that holds an
    /// entry keeps its own `Arc`, and what the workers built ahead for the
    /// next owner (keys of the window) is computed again on use. Under lever
    /// A's conditions; off with `RUSTRED_P_RELEASE_MEMOS_BY_OWNER=0` (or
    /// lever A's switch). Called with each key in walk order: before its
    /// step on one thread, at its absorption on several.
    fn memos_at_owner_change(&mut self, key: &PKey) {
        let PKey::Apply { class, .. } = key else {
            return;
        };
        let Ok(slot) = self.stepper.engine.owner(*class) else {
            return;
        };
        let phase = self.stepper.engine.phases.apply(slot.t);
        if !self.owner_mark.passes(phase, slot.rank)
            || !release_memos_by_owner()
            || !release_memos_by_phase()
            || !self.forward_end_release
            || !super::cache_budget::release_kernel_memos_requested()
            || self
                .stepper
                .library
                .program_budget()
                .is_some_and(|budget| budget.active_requests() > 1)
        {
            return;
        }
        let started = std::time::Instant::now();
        let (insertion, insertion_bytes) = super::step_memo::release_insertion_entries();
        let (kernel, kernel_bytes) = super::cache_budget::release_kernel_memos();
        let releases = &mut self.owner_releases;
        releases.changes += 1;
        releases.insertion += insertion;
        releases.insertion_bytes += insertion_bytes;
        releases.kernel += kernel;
        releases.kernel_bytes += kernel_bytes;
        releases.seconds += started.elapsed().as_secs_f64();
    }

    /// walk1 (lever A): at the end of an Apply phase (with the programs of
    /// [`Self::programs_at_phase_end`]), the memo state of the finished phase
    /// goes: the step memos' Insertion entries
    /// ([`super::step_memo::release_insertion_entries`]), which hold their
    /// numerator tables, then every kernel-memo slot nothing else holds
    /// ([`super::cache_budget::release_kernel_memos`]: numerator tables,
    /// bubble ratios, carpet weights). Value-neutral: each entry is a pure
    /// function of its key and is computed again on a later miss (counted:
    /// `re-insertions` of the cache report for kernel memos). Not when
    /// another request of the process is in its forward pass (`shared`) or
    /// keeps its memos for a next request (no forward-end release), and only
    /// where the forward end releases the kernel memos too
    /// ([`super::cache_budget::release_kernel_memos_requested`]: a process
    /// whose whole run is one terminal reduction, or
    /// `RUSTRED_P_RELEASE_KERNEL_MEMOS=1`), since the kernel memos are
    /// process-wide; off with `RUSTRED_P_RELEASE_MEMOS_BY_PHASE=0|off|false`.
    fn memos_at_phase_end(&mut self, phase: usize, memos: bool, report: bool, shared: bool) {
        let apply = !phase.is_multiple_of(2);
        let owners = std::mem::take(&mut self.owner_releases);
        if report && owners.changes > 0 {
            eprintln!(
                "rustred memos at {} owner changes of phase {phase}: released {} step-memo Insertion entries / {:.3} GB \
                 and {} kernel-memo entries / {:.3} GB (their numerator tables included), {:.1} s",
                owners.changes,
                owners.insertion,
                owners.insertion_bytes as f64 / 1e9,
                owners.kernel,
                owners.kernel_bytes as f64 / 1e9,
                owners.seconds,
            );
        }
        if !(memos && apply)
            || shared
            || !self.forward_end_release
            || !super::cache_budget::release_kernel_memos_requested()
        {
            return;
        }
        let (insertion, insertion_bytes) = super::step_memo::release_insertion_entries();
        let (kernel, kernel_bytes) = super::cache_budget::release_kernel_memos();
        if report {
            eprintln!(
                "rustred memos at the end of phase {phase}: released {insertion} step-memo Insertion entries / {:.3} GB \
                 and {kernel} kernel-memo entries / {:.3} GB (their numerator tables included)",
                insertion_bytes as f64 / 1e9,
                kernel_bytes as f64 / 1e9,
            );
        }
    }
}

impl<'l> ConcurrentOrderedKernel for PKernel<'l, '_> {
    type Account = PAccount;
    type Detached = PStepper<'l>;
    type Stepper<'s>
        = PStepper<'s>
    where
        Self: 's;

    fn stepper(&self) -> Option<PStepper<'_>> {
        Some(self.stepper)
    }

    fn detached_stepper(&self) -> Option<PStepper<'l>> {
        Some(self.stepper)
    }

    fn absorb(
        &mut self,
        key: &PKey,
        account: PAccount,
        request: &mut ReductionRequest,
        work: &mut ReductionStatistics,
    ) -> Result<(), PError> {
        self.account(account, request, work)?;
        self.note_outside(key);
        self.memos_at_owner_change(key);
        Ok(())
    }
}

impl OrderedStepCacheKernel for PKernel<'_, '_> {
    fn step_cache_shard(&mut self, key: &PKey) -> Option<OrderedStepShard> {
        self.stepper.shard(key)
    }

    fn step_may_record(&self, key: &PKey) -> bool {
        self.stepper.outside_of(key).is_none()
    }

    fn step_cache_hit(&mut self, key: &PKey) -> Result<(), PError> {
        self.note_outside(key);
        if let Some(census) = self.census() {
            census.cache_hit();
        }
        Ok(())
    }

    fn step_cache_key(&self, stage: NodeStage, view: IntegralKey) -> Result<PKey, PError> {
        self.stepper.recorded_key(stage, view)
    }

    fn step_cache_refresh(&self, step: OrderedStep<PKey>) -> Result<OrderedStep<PKey>, PError> {
        self.stepper.refresh_canonical(step)
    }

    fn step_cache_refresh_is_identity(&self) -> bool {
        !self.stepper.canonical
            || REFRESH_CLASSES
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
    }
}

/// Owner classes whose Apply children are canonicalised again when a step is
/// replayed from a step cache (dry census, R4a): a cache forked from another
/// program whose order of these owners differs holds representatives chosen
/// in the old order. Process-wide; empty (the default) changes nothing.
static REFRESH_CLASSES: std::sync::RwLock<BTreeSet<u64>> = std::sync::RwLock::new(BTreeSet::new());

/// needs-compose: TARGET-MASTER DESCENT PRUNING. When set, a scheduled key whose owner class (its Apply class, or the owner /
/// routed class of its Route sector) is not in this set is dropped (treated as contributing nothing). Sound for the
/// coefficients of the target terminals when the set is closed upwards under the topology DAG (every owner whose sector
/// contains a target terminal's sector as a contraction minor), because the decomposition onto the terminals is unique and a
/// terminal enters only the reduction of keys whose sector contains it. The coefficients of all other terminals are then
/// WRONG by design. Process-wide, set once; unset = no pruning. Never use with a persistent step cache.
static TARGET_KEEP: std::sync::OnceLock<std::collections::HashSet<u64>> =
    std::sync::OnceLock::new();
static TARGET_PRUNED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Set the kept owner classes of [`TARGET_KEEP`] (once per process).
pub fn set_target_keep_classes(classes: std::collections::HashSet<u64>) -> bool {
    TARGET_KEEP.set(classes).is_ok()
}

/// Keys dropped by [`TARGET_KEEP`] so far in this process.
pub fn target_pruned_count() -> u64 {
    TARGET_PRUNED.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn target_pruning_on() -> bool {
    TARGET_KEEP.get().is_some()
}

/// Set the classes of [`REFRESH_CLASSES`] for the requests that start after
/// this call (dry census only; never set it while a cache serves programs
/// that disagree on any other owner).
pub fn set_step_cache_refresh_classes(classes: BTreeSet<u64>) {
    *REFRESH_CLASSES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = classes;
}

impl PStepper<'_> {
    /// Canonicalise again (in the current owners' orders) the Apply children
    /// of the [`REFRESH_CLASSES`] of a replayed step, merging children that
    /// meet and dropping sums that cancel, as the step itself would.
    #[allow(clippy::mutable_key_type)] // PKey views cache their IntegralKey lazily; Hash/Ord read only the packed powers (rr-alloc)
    fn refresh_canonical(&self, step: OrderedStep<PKey>) -> Result<OrderedStep<PKey>, PError> {
        if !self.canonical {
            return Ok(step);
        }
        let classes = REFRESH_CLASSES
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if classes.is_empty()
            || !step
                .terms
                .keys()
                .any(|key| matches!(key, PKey::Apply { class, .. } if classes.contains(&class.0)))
        {
            return Ok(step);
        }
        let OrderedStep {
            terms,
            terminals,
            nonzero_conditions,
        } = step;
        let context = self.library.coefficient_context();
        let mut out = StepTerms::new();
        for (key, coefficient) in terms {
            let (key, coefficient) = match &key {
                PKey::Apply { class, view } if classes.contains(&class.0) => {
                    let slot = self.engine.owner(*class)?;
                    let slots = view.slots();
                    let (powers, tag_slots) = self.engine.split(slot.presentation, &slots)?;
                    let tag = GammaTag::decode_dense(tag_slots)?;
                    self.apply_key(*class, powers, &tag, coefficient)?
                }
                _ => (key, coefficient),
            };
            merge_terms(context, &self.limits, &mut out, key, coefficient)?;
        }
        Ok(OrderedStep {
            terms: out,
            terminals,
            nonzero_conditions,
        })
    }
}

impl<'l> ConcurrentStepCacheKernel for PKernel<'l, '_> {
    fn stepper_shard<'s>(stepper: &PStepper<'s>, key: &PKey) -> Option<OrderedStepShard>
    where
        Self: 's,
    {
        stepper.shard(key)
    }

    fn stepper_key<'s>(
        stepper: &PStepper<'s>,
        stage: NodeStage,
        view: IntegralKey,
    ) -> Result<PKey, PError>
    where
        Self: 's,
    {
        stepper.recorded_key(stage, view)
    }

    fn stepper_may_record<'s>(stepper: &PStepper<'s>, key: &PKey) -> bool
    where
        Self: 's,
    {
        stepper.outside_of(key).is_none()
    }

    fn detached_may_record(stepper: &PStepper<'l>, key: &PKey) -> bool {
        stepper.outside_of(key).is_none()
    }

    fn detached_shard(stepper: &PStepper<'l>, key: &PKey) -> Option<OrderedStepShard> {
        stepper.shard(key)
    }

    fn detached_key(
        stepper: &PStepper<'l>,
        stage: NodeStage,
        view: IntegralKey,
    ) -> Result<PKey, PError> {
        stepper.recorded_key(stage, view)
    }
}

#[cfg(test)]
mod interruption_tests {
    use super::*;
    use symbolica::utils::resources::{ResourceBudget, ResourceLimits};

    /// A route preparation cut off by an exhausted budget (a cancelled
    /// request, a deadline) is not kept: the next request prepares the route
    /// again instead of refusing with the first request's error (before, the
    /// memo kept it and the library refused every later request with
    /// "malformed p library ... request cancelled").
    #[test]
    fn a_route_cut_off_by_an_interruption_is_prepared_again() {
        let library = crate::propagator::testing::boxed_kite_library().unwrap();
        let engine = library.started_engine().unwrap();
        let sectors: Vec<_> = (0..engine.census.owner_count() as u32)
            .filter_map(|index| engine.census.owner(index).map(|(sector, _, _)| sector))
            .collect();
        let (presentation, support, class, map) = sectors
            .into_iter()
            .find_map(|(presentation, support)| {
                match engine.sector(&library, presentation, support) {
                    Ok(Sector::Routed { class, map }) => Some((presentation, support, class, map)),
                    _ => None,
                }
            })
            .expect("a routed sector");
        let owner = engine.owner(class).unwrap();
        let source = library.presentation(presentation);
        let target = library.presentation(owner.presentation);
        let compile = || compile_route(source, target, map, support, owner.support);
        let cell = engine.route_cell(presentation, support).unwrap();
        let exhausted = ResourceBudget::new(ResourceLimits {
            max_process_rss_bytes: None,
            max_elapsed: Some(std::time::Duration::ZERO),
        });
        let cut = exhausted.run(|| {
            std::thread::sleep(std::time::Duration::from_millis(2));
            cell.get_or_init(compile).map(|_| ())
        });
        let error = cut.expect_err("the exhausted budget cuts the route off");
        assert!(error.is_interruption(), "{error}");
        assert!(!error.to_string().contains("malformed"), "{error}");
        assert!(cell.get().is_none(), "the interruption must not be kept");
        assert!(cell.get_or_init(compile).is_ok());
        assert!(cell.get().is_some_and(Result::is_ok));
    }

    fn stepper<'l>(library: &'l PLibrary, engine: &'l PEngine) -> PStepper<'l> {
        PStepper {
            library,
            engine,
            limits: ReductionLimits::default(),
            census: PCensusMode::OFF,
            canonical: true,
            canonical_routes: true,
            prefer_high: false,
            zero_pruning: None,
            warm: &[],
            staged: false,
            counted: false,
            retain: false,
        }
    }

    /// The automorphisms of a routed sector whose route is cut off by an
    /// exhausted budget are not kept as an empty group (before, the request
    /// after a cancellation reduced that sector without its symmetries): the
    /// next request finds the group a fresh library finds.
    #[test]
    fn a_route_orbit_cut_off_by_an_interruption_is_prepared_again() {
        let fresh = crate::propagator::testing::boxed_kite_library().unwrap();
        let fresh_engine = fresh.started_engine().unwrap();
        let fresh_stepper = stepper(&fresh, fresh_engine);
        let sectors: Vec<_> = (0..fresh_engine.census.owner_count() as u32)
            .filter_map(|index| {
                fresh_engine
                    .census
                    .owner(index)
                    .map(|(sector, _, _)| sector)
            })
            .filter(|sector| !fresh_engine.owner_sectors.contains_key(sector))
            .collect();
        let (presentation, support, group) = sectors
            .into_iter()
            .find_map(|(presentation, support)| {
                let orbit = fresh_stepper.route_orbit(presentation, support).unwrap()?;
                (!orbit.actions.is_empty()).then(|| (presentation, support, orbit.actions.clone()))
            })
            .expect("a routed sector with a symmetry");

        let library = crate::propagator::testing::boxed_kite_library().unwrap();
        let engine = library.started_engine().unwrap();
        let stepper = stepper(&library, engine);
        let exhausted = ResourceBudget::new(ResourceLimits {
            max_process_rss_bytes: None,
            max_elapsed: Some(std::time::Duration::ZERO),
        });
        let cut = exhausted.run(|| {
            std::thread::sleep(std::time::Duration::from_millis(2));
            stepper.route_orbit(presentation, support).map(|_| ())
        });
        let error = cut.expect_err("the exhausted budget cuts the route off");
        assert!(error.is_interruption(), "{error}");
        assert!(
            engine
                .route_orbit_cell(presentation, support)
                .unwrap()
                .get()
                .is_none()
        );
        assert!(
            engine
                .route_cell(presentation, support)
                .unwrap()
                .get()
                .is_none()
        );
        let orbit = stepper
            .route_orbit(presentation, support)
            .unwrap()
            .expect("a routed sector");
        assert_eq!(orbit.actions, group);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::propagator::census::{PCensus, PClassRecord};
    use crate::propagator::class::OwnerClassKey;
    use crate::propagator::lane::{LaneRoles, OwnerLane};
    use crate::propagator::library::POwnerSpec;
    use crate::propagator::presentation::{PresentationKind, Slot, SlotLine};
    use crate::propagator::step::PLaneStep;

    const BUBBLE: PresentationId = PresentationId(1);

    #[test]
    fn only_requests_with_a_forward_end_release_release_programs_by_phase() {
        assert!(!ends_with_forward_release(&OrderedWeightArithmetic::Exact));
        assert!(ends_with_forward_release(
            &OrderedWeightArithmetic::ModularSampled(Default::default(), Default::default())
        ));
        assert!(ends_with_forward_release(
            &OrderedWeightArithmetic::ModularPolynomial(Default::default(), Default::default())
        ));
    }

    /// walk1 (batch-5 WK-1b): an owner is done when a key of its Apply phase
    /// lies below every owner stepped before in that phase; the first key of
    /// a phase, keys of the same owner and keys out of order finish nothing.
    #[test]
    fn an_owner_is_done_when_its_phase_passes_below_it() {
        let mut mark = OwnerMark::default();
        assert!(!mark.passes(3, 90), "the first key of a phase");
        assert!(!mark.passes(3, 90), "the same owner");
        assert!(mark.passes(3, 70), "below owner 90");
        assert!(!mark.passes(3, 80), "above the mark: nothing moves");
        assert!(!mark.passes(3, 70));
        assert!(mark.passes(3, 12));
        assert_eq!(mark, OwnerMark(Some((3, 12))));
        assert!(!mark.passes(5, 60), "a new phase starts its own mark");
        assert!(mark.passes(5, 59));
        assert!(
            !mark.passes(3, 1),
            "a key of another phase restarts the mark"
        );
        assert_eq!(mark, OwnerMark(Some((3, 1))));
    }

    fn presentation(
        context: &CoefficientContext,
        id: u32,
        loops: u8,
        momenta: &[&[i64]],
    ) -> Presentation {
        let slots = momenta
            .iter()
            .map(|momentum| {
                Slot::Line(SlotLine {
                    momentum: momentum.to_vec(),
                    eps_units: 0,
                })
            })
            .collect();
        Presentation::from_slots(
            PresentationId(id),
            PresentationKind::EpsNode,
            &format!("presentation {id}"),
            loops,
            slots,
            context,
            None,
        )
        .unwrap()
    }

    /// A kite and a bubble with a missing owner on its full sector, and no
    /// terminal but `Unit`. Keys have the 21 slots of the kite: a view of the
    /// bubble ends in 3 slots of padding, a terminal key in 2.
    fn library() -> (PLibrary, OwnerClassId) {
        library_with_program(OwnerProgram::Missing { ledger: 0 })
    }

    fn library_with_program(program: OwnerProgram) -> (PLibrary, OwnerClassId) {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let mut census = PCensus::default();
        let class = census
            .insert_class(PClassRecord {
                key: OwnerClassKey {
                    loops: 1,
                    lines: 2,
                    eps_lines: 0,
                    canonical: Arc::from(&b"bubble"[..]),
                },
                owner: (BUBBLE, 0b11),
                node: None,
                nodes: Vec::new(),
                t: 2,
                eps_lines: 0,
            })
            .unwrap();
        // A one-line massless bubble is scaleless; the other one-line mask
        // remains absent so the zero-pruning tests also exercise a census gap.
        census.sectors.insert((BUBBLE, 0b01), PSectorFate::Zero);
        let mut builder = PLibrary::builder(context.clone(), 1..=2);
        builder
            .add_presentation(presentation(
                &context,
                0,
                2,
                &[
                    &[1, 0, 0],
                    &[0, 1, 0],
                    &[1, 0, -1],
                    &[0, 1, -1],
                    &[1, -1, 0],
                ],
            ))
            .unwrap();
        builder
            .add_presentation(presentation(&context, 1, 1, &[&[1, 0], &[1, -1]]))
            .unwrap();
        builder.set_census(census).unwrap();
        builder
            .add_owner_with_program(
                POwnerSpec {
                    class,
                    lane: OwnerLane::Custom,
                    presentation: BUBBLE,
                    node: None,
                    roles: LaneRoles::None,
                    edge_maps: Vec::new(),
                    payload: None,
                    custom: None,
                    terminals: Vec::new(),
                },
                program,
            )
            .unwrap();
        (builder.build().unwrap(), class)
    }

    /// `key` one slot short, and with a nonzero last slot.
    fn damaged(key: &IntegralKey) -> [IntegralKey; 2] {
        let mut padded = key.powers().to_vec();
        *padded.last_mut().unwrap() = 1;
        [
            IntegralKey::try_new(key.powers()[1..].iter().copied()).unwrap(),
            IntegralKey::try_new(padded).unwrap(),
        ]
    }

    #[test]
    fn a_view_outside_the_layout_of_the_library_is_refused() {
        let (library, class) = library();
        let engine = PEngine::new(&library).unwrap();
        let tag = GammaTag::from_pairs([(1, 2)]).unwrap();
        let packed = engine.view(&[1, 1], &tag).unwrap();
        let view = packed.integral().clone();
        assert_eq!(view.powers().len(), 21);
        let (powers, tag_slots) = engine.split(BUBBLE, view.powers()).unwrap();
        assert_eq!(powers, [1, 1]);
        assert_eq!(GammaTag::decode_dense(tag_slots).unwrap(), tag);
        for damaged in damaged(&view) {
            assert!(matches!(
                engine.split(BUBBLE, damaged.powers()),
                Err(PError::MalformedLibrary(_))
            ));
        }
        // And so is the identity of a record, whichever stage it names.
        let stepper = PStepper {
            library: &library,
            engine: &engine,
            limits: ReductionLimits::default(),
            census: PCensusMode::OFF,
            canonical: true,
            canonical_routes: true,
            prefer_high: false,
            zero_pruning: None,
            warm: &[],
            staged: false,
            counted: false,
            retain: false,
        };
        assert_eq!(
            stepper.recorded_key(NodeStage::ClassRoute(1), view.clone()),
            Ok(PKey::Route {
                presentation: BUBBLE,
                view: packed.clone()
            })
        );
        assert_eq!(
            stepper.recorded_key(NodeStage::ClassApply(class.0), view.clone()),
            Ok(PKey::Apply {
                class,
                view: packed.clone()
            })
        );
        let stale = |result: Result<PKey, PError>| {
            matches!(
                result,
                Err(PError::Engine(ReductionError::OrderedStepCache { .. }))
            )
        };
        for damaged in damaged(&view) {
            for stage in [NodeStage::ClassRoute(1), NodeStage::ClassApply(class.0)] {
                assert!(stale(stepper.recorded_key(stage, damaged.clone())));
            }
        }
        for stage in [
            NodeStage::ClassRoute(2),
            NodeStage::ClassApply(class.0 ^ 1),
            NodeStage::Integral,
            NodeStage::Route,
            NodeStage::Apply(0b11),
        ] {
            assert!(stale(stepper.recorded_key(stage, view.clone())));
        }
    }

    #[test]
    fn a_terminal_key_of_a_record_is_checked_like_a_new_one() {
        let (library, _) = library();
        let engine = PEngine::new(&library).unwrap();
        let tag = GammaTag::from_pairs([(-1, 3)]).unwrap();
        let unit = engine.terminal_key(PTerminalId(0), &tag).unwrap();
        assert_eq!(
            engine.decode_terminal(&unit, 0),
            Ok((PTerminalId(0), tag.clone()))
        );
        let unknown = engine.terminal_key(PTerminalId(1), &tag).unwrap();
        let [short, padded] = damaged(&unit);
        for key in [unknown, short, padded] {
            assert!(
                matches!(
                    engine.decode_terminal(&key, 0),
                    Err(PError::MalformedLibrary(_))
                ),
                "{key:?}"
            );
        }
    }

    /// Reachable only from a record: a step never writes such a key.
    #[test]
    fn an_apply_key_off_the_sector_of_its_owner_is_refused() {
        let (library, class) = library();
        let engine = PEngine::new(&library).unwrap();
        let stepper = PStepper {
            library: &library,
            engine: &engine,
            limits: ReductionLimits::default(),
            census: PCensusMode::OFF,
            canonical: true,
            canonical_routes: true,
            prefer_high: false,
            zero_pruning: None,
            warm: &[],
            staged: false,
            counted: false,
            retain: false,
        };
        let inside = engine.view(&[1, 1], &GammaTag::one()).unwrap();
        assert!(matches!(
            stepper.apply_step(class, &inside),
            Err(PError::MissingOwner { .. })
        ));
        let pinched = engine.view(&[1, 0], &GammaTag::one()).unwrap();
        assert!(matches!(
            stepper.apply_step(class, &pinched),
            Err(PError::MalformedLibrary(_))
        ));
    }

    #[test]
    fn known_zero_pruning_preserves_default_tags_conditions_and_cancellation() {
        let (library, _) = library();
        let engine = PEngine::new(&library).unwrap();
        let counters = ZeroPruningCounters::default();
        let off = PStepper {
            library: &library,
            engine: &engine,
            limits: ReductionLimits::default(),
            census: PCensusMode::OFF,
            canonical: false,
            canonical_routes: false,
            prefer_high: false,
            zero_pruning: None,
            warm: &[],
            staged: false,
            counted: false,
            retain: false,
        };
        let on = PStepper {
            zero_pruning: Some(&counters),
            ..off
        };
        let one = library.coefficient_context().one();
        let tag = GammaTag::from_pairs([(1, 2)]).unwrap();
        let other_tag = GammaTag::from_pairs([(-1, 3)]).unwrap();
        let child = |powers: Vec<i64>, tag: &GammaTag, coefficient: Coefficient| PChild {
            stage: PStage::Route,
            presentation: BUBBLE,
            powers,
            tag: tag.clone(),
            coefficient,
        };
        let output = PStepOut {
            children: vec![
                child(vec![1, 0], &tag, one.clone()),
                child(vec![1, 1], &tag, one.clone()),
                child(vec![1, 1], &tag, one.clone()),
                child(vec![1, 1], &tag, -one.clone()),
                child(vec![1, 1], &other_tag, one.clone()),
            ],
            terminals: vec![(PTerminalId(0), tag.clone(), one.clone())],
            conditions: vec![one.clone()],
        };
        // A request that does not report the counters prunes alike and
        // touches no counter.
        let quiet_counters = ZeroPruningCounters::new(false);
        let quiet = PStepper {
            zero_pruning: Some(&quiet_counters),
            ..off
        };
        let quietly = quiet.ordered_step(output.clone()).unwrap();
        let old = off.ordered_step(output.clone()).unwrap();
        let pruned = on.ordered_step(output).unwrap();
        assert_eq!(quietly.terms, pruned.terms);
        assert_eq!(quietly.terminals, pruned.terminals);
        assert_eq!(quietly.nonzero_conditions, pruned.nonzero_conditions);
        assert_eq!(
            quiet_counters
                .canonical_candidates
                .load(AtomicOrdering::Relaxed),
            0
        );
        assert_eq!(quiet_counters.known_zero.load(AtomicOrdering::Relaxed), 0);
        let zero = engine.route_key(BUBBLE, &[1, 0], &tag).unwrap();
        let first = engine.route_key(BUBBLE, &[1, 1], &tag).unwrap();
        let second = engine.route_key(BUBBLE, &[1, 1], &other_tag).unwrap();
        // The default has exactly the old three coalesced tagged children.
        assert_eq!(old.terms.len(), 3);
        for key in [&zero, &first, &second] {
            assert_eq!(old.terms.get(key), Some(&one));
        }
        assert_eq!(pruned.terms.len(), 2);
        assert!(!pruned.terms.contains_key(&zero));
        for key in [&first, &second] {
            assert_eq!(pruned.terms.get(key), Some(&one));
        }
        assert_eq!(pruned.terminals, old.terminals);
        assert_eq!(pruned.nonzero_conditions, old.nonzero_conditions);
        assert_eq!(
            counters.canonical_candidates.load(AtomicOrdering::Relaxed),
            5
        );
        assert_eq!(counters.known_zero.load(AtomicOrdering::Relaxed), 1);
        assert!(
            on.route_step(BUBBLE, &engine.view(&[1, 0], &tag).unwrap())
                .unwrap()
                .terms
                .is_empty()
        );
    }

    #[test]
    fn known_zero_pruning_refuses_gaps_and_preserves_coefficient_admission() {
        let (library, _) = library();
        let engine = PEngine::new(&library).unwrap();
        let counters = ZeroPruningCounters::default();
        let stepper = PStepper {
            library: &library,
            engine: &engine,
            limits: ReductionLimits::default(),
            census: PCensusMode::OFF,
            canonical: false,
            canonical_routes: false,
            prefer_high: false,
            zero_pruning: Some(&counters),
            warm: &[],
            staged: false,
            counted: false,
            retain: false,
        };
        let tag = GammaTag::one();
        let one = library.coefficient_context().one();
        let gap = engine.route_key(BUBBLE, &[0, 1], &tag).unwrap();
        assert!(matches!(
            stepper.keep_canonical_child(&gap, &one),
            Err(PError::MalformedLibrary(_))
        ));
        assert_eq!(counters.known_zero.load(AtomicOrdering::Relaxed), 0);
        let foreign = CoefficientContext::try_new(["x"])
            .unwrap()
            .parameter("x")
            .unwrap();
        let output = PStepOut {
            children: vec![PChild {
                stage: PStage::Route,
                presentation: BUBBLE,
                powers: vec![1, 0],
                tag,
                coefficient: foreign,
            }],
            ..Default::default()
        };
        assert!(matches!(
            stepper.ordered_step(output),
            Err(PError::ContextMismatch)
        ));
        assert_eq!(counters.known_zero.load(AtomicOrdering::Relaxed), 0);
    }

    /// vk5l WP1: a kite owner whose one rule hands every key down to the
    /// bubble corner `I(1,1)`.
    struct HandDownLane;

    impl PLaneStep for HandDownLane {
        fn lane(&self) -> OwnerLane {
            OwnerLane::Custom
        }

        fn step(&self, cx: &PStepContext<'_>, key: &PKeyView<'_>) -> Result<PStepOut, PError> {
            Ok(PStepOut {
                children: vec![PChild {
                    stage: PStage::Route,
                    presentation: BUBBLE,
                    powers: vec![1, 1],
                    tag: key.tag.clone(),
                    coefficient: cx.library.coefficient_context().one(),
                }],
                ..PStepOut::default()
            })
        }
    }

    /// vk5l WP1: the kite (presentation 0, owner [`HandDownLane`]) above the
    /// bubble whose owner has no program; `open` declares the bubble's node
    /// `T266` not closed.
    fn hand_down_library(open: bool) -> PLibrary {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let mut census = PCensus::default();
        let record = |name: &'static [u8], presentation, support, loops, t| PClassRecord {
            key: OwnerClassKey {
                loops,
                lines: t,
                eps_lines: 0,
                canonical: Arc::from(name),
            },
            owner: (presentation, support),
            node: None,
            nodes: Vec::new(),
            t,
            eps_lines: 0,
        };
        let bubble = census
            .insert_class(record(b"bubble", BUBBLE, 0b11, 1, 2))
            .unwrap();
        let kite = census
            .insert_class(record(b"kite", PresentationId(0), 0b11111, 2, 5))
            .unwrap();
        census.sectors.insert((BUBBLE, 0b01), PSectorFate::Zero);
        let mut builder = PLibrary::builder(context.clone(), 1..=2);
        builder
            .add_presentation(presentation(
                &context,
                0,
                2,
                &[
                    &[1, 0, 0],
                    &[0, 1, 0],
                    &[1, 0, -1],
                    &[0, 1, -1],
                    &[1, -1, 0],
                ],
            ))
            .unwrap();
        builder
            .add_presentation(presentation(&context, 1, 1, &[&[1, 0], &[1, -1]]))
            .unwrap();
        builder.set_census(census).unwrap();
        let spec = |class, presentation| POwnerSpec {
            class,
            lane: OwnerLane::Custom,
            presentation,
            node: None,
            roles: LaneRoles::None,
            edge_maps: Vec::new(),
            payload: None,
            custom: None,
            terminals: Vec::new(),
        };
        builder
            .add_owner_with_program(spec(bubble, BUBBLE), OwnerProgram::Missing { ledger: 7 })
            .unwrap();
        builder
            .add_owner_with_program(
                spec(kite, PresentationId(0)),
                OwnerProgram::Lane(Arc::new(HandDownLane)),
            )
            .unwrap();
        if open {
            builder
                .declare_open_node(bubble, "T266", "stuck: not closed")
                .unwrap();
            assert!(builder.declare_open_node(bubble, "T266", "again").is_err());
        }
        builder.build().unwrap()
    }

    fn hand_down(
        library: &PLibrary,
        uncovered: super::super::library::PUncoveredPolicy,
    ) -> Result<super::super::library::PReduction, PError> {
        library.reduce(super::super::library::PReductionRequest {
            inputs: vec![(
                PresentationId(0),
                IntegralKey::try_new([1, 1, 1, 1, 1]).unwrap(),
                library.coefficient_context().one(),
            )],
            arithmetic: OrderedWeightArithmetic::Exact,
            scheduler: OrderedSchedulerOptions {
                threads: 1,
                ..Default::default()
            },
            step_cache: None,
            uncovered,
            onto_masters: false,
            limits: ReductionLimits::default(),
            inspector: None,
        })
    }

    /// vk5l WP1 (c): a key handed down to a node declared not closed is
    /// `NodeNotClosed` naming node, status, key and the original request;
    /// undeclared it stays `MissingOwner` (unchanged); under Retain the key
    /// is a residual named by its node, and a `MissingOwner` stays an error.
    #[test]
    fn a_key_reaching_a_node_not_closed_names_node_key_and_request() {
        use super::super::library::PUncoveredPolicy;
        let plain = hand_down_library(false);
        assert!(matches!(
            hand_down(&plain, PUncoveredPolicy::Reject),
            Err(PError::MissingOwner { ledger: 7, .. })
        ));
        assert!(matches!(
            hand_down(&plain, PUncoveredPolicy::Retain),
            Err(PError::MissingOwner { .. })
        ));
        let library = hand_down_library(true);
        assert_eq!(library.open_nodes().len(), 1);
        library.set_source("/pkg/a b");
        let error = hand_down(&library, PUncoveredPolicy::Reject).unwrap_err();
        match &error {
            PError::NodeNotClosed {
                node,
                key,
                status,
                request,
                ..
            } => {
                assert_eq!(
                    (node.as_str(), status.as_str()),
                    ("T266", "stuck: not closed")
                );
                assert_eq!(key.powers(), [1, 1]);
                let request = request.as_ref().unwrap();
                assert_eq!(request.inputs[0].powers, [1, 1, 1, 1, 1]);
                assert_eq!(request.inputs[0].family, "presentation 0");
                assert_eq!(request.library, library.identity());
                assert!(
                    request
                        .reproduce
                        .ends_with("reduce '/pkg/a b' p0:1,1,1,1,1"),
                    "{}",
                    request.reproduce
                );
            }
            other => panic!("expected NodeNotClosed, got {other:?}"),
        }
        let text = error.to_string();
        assert!(
            text.contains("no closed reduction for node T266") && text.contains("key [1, 1]"),
            "{text}"
        );
        let kept = hand_down(&library, PUncoveredPolicy::Retain).unwrap();
        assert_eq!(kept.terms.len(), 1);
        let super::super::library::PBasis::Residual(id) = kept.terms[0].basis else {
            panic!("a residual");
        };
        let named = library.residual_terminal(id).unwrap().unwrap();
        assert_eq!((named.node.as_str(), named.boxed), ("T266", false));
        assert_eq!(named.key.powers(), [1, 1]);
        assert!(matches!(named.retained, Some(PError::NodeNotClosed { .. })));
    }

    /// A native fixture with one explicit zero child, two nonzero tagged
    /// terminals, and a nontrivial condition. It uses the actual Ordered cache,
    /// canonical keys, coefficient context and terminal decoding.
    struct PruningCacheLane;

    impl PLaneStep for PruningCacheLane {
        fn lane(&self) -> OwnerLane {
            OwnerLane::Custom
        }

        fn step(&self, cx: &PStepContext<'_>, key: &PKeyView<'_>) -> Result<PStepOut, PError> {
            let context = cx.library.coefficient_context();
            let d = context.parameter("d").unwrap();
            Ok(PStepOut {
                children: vec![PChild {
                    stage: PStage::Route,
                    presentation: BUBBLE,
                    powers: vec![1, 0],
                    tag: key.tag.add(&GammaTag::from_pairs([(1, 2)])?),
                    coefficient: context.one(),
                }],
                terminals: vec![
                    (
                        PTerminalId(0),
                        key.tag.add(&GammaTag::from_pairs([(1, 2)])?),
                        d.clone(),
                    ),
                    (
                        PTerminalId(0),
                        key.tag.add(&GammaTag::from_pairs([(-1, 3)])?),
                        context.one(),
                    ),
                ],
                conditions: vec![d],
            })
        }
    }

    /// Run by the parent test in separate processes: no concurrent environment
    /// mutation, and each process captures the production flag exactly once.
    #[test]
    fn known_zero_cache_fixture_process() {
        use super::super::library::{PReductionRequest, PUncoveredPolicy};
        use crate::reduction::OrderedStepCacheBinding;
        use crate::solver::UnresolvedPolicy;

        let Ok(action) = std::env::var("RUSTRED_TEST_PRUNING_CACHE_ACTION") else {
            return;
        };
        let root =
            std::path::PathBuf::from(std::env::var_os("RUSTRED_TEST_PRUNING_CACHE_ROOT").unwrap());
        let on = super::super::library::prune_zero_children_enabled();
        let mode = if on { "on" } else { "off" };
        let (library, _) = library_with_program(OwnerProgram::Lane(Arc::new(PruningCacheLane)));
        library.set_orbit_canonicalization(false);
        let context = library.coefficient_context();
        let mut legacy = library.identity();
        assert!(!crate::reduction::ordered_reduction::p_requests_run_the_adjoint_tail());
        legacy.push_str(",P_ADJOINT_TAIL=off");
        // M5 batch 4: pruning is the default; the identity of a process that
        // does NOT prune carries the marker.
        let marker = ",P_PRUNE_ZERO_CHILDREN=off";
        // memint1 batch 2: the staged Route (the default) is in the identity.
        let staged = if super::route_staged_requested() {
            ",P_ROUTE_STAGED=on"
        } else {
            ""
        };
        for (route, high, suffix) in [
            (true, true, "-sector-domain"),
            (false, true, "-apply-domain"),
            (true, false, "-least-sector-domain"),
            (false, false, "-apply-least-domain"),
        ] {
            library.set_orbit_canonicalization(true);
            library.set_route_canonicalization(route);
            library.set_orbit_prefer_high(high);
            assert_eq!(
                library.step_identity(),
                format!(
                    "{},P_ORBIT_CANON_VERSION={}{suffix},P_ADJOINT_TAIL=off{}{staged}",
                    library.identity(),
                    super::super::P_ORBIT_CANON_VERSION,
                    if on { "" } else { marker }
                )
            );
        }
        library.set_orbit_canonicalization(false);
        let expected_identity = format!("{legacy}{}{staged}", if on { "" } else { marker });
        assert_eq!(library.step_identity(), expected_identity);
        let binding = library.step_cache_binding().unwrap();
        assert_eq!(binding.family_fingerprint, expected_identity);
        let request = |cache| PReductionRequest {
            inputs: vec![(BUBBLE, IntegralKey::try_new([1, 1]).unwrap(), context.one())],
            arithmetic: OrderedWeightArithmetic::Exact,
            scheduler: OrderedSchedulerOptions {
                threads: 1,
                ..Default::default()
            },
            step_cache: cache,
            uncovered: PUncoveredPolicy::Reject,
            onto_masters: false,
            limits: ReductionLimits::default(),
            inspector: None,
        };
        if action == "reject-other" {
            let other_mode = if on { "off" } else { "on" };
            assert!(matches!(
                OrderedStepCache::open(root.join(other_mode), binding, Default::default()),
                Err(ReductionError::OrderedStepCache { .. })
            ));
            let other_identity = if on {
                format!("{legacy}{marker}")
            } else {
                legacy
            };
            let wrong = OrderedStepCacheBinding::new(
                crate::reduction::OrderedStepCacheAdapter::PropagatorLibrary,
                other_identity,
                context,
                Some(UnresolvedPolicy::Reject),
            );
            assert!(matches!(
                library.reduce(request(Some(OrderedStepCache::in_memory(
                    wrong,
                    Default::default()
                )))),
                Err(PError::Engine(ReductionError::OrderedStepCache { .. }))
            ));
            return;
        }
        assert_eq!(action, "roundtrip");
        let uncached = library.reduce(request(None)).unwrap();
        assert_eq!(uncached.terms.len(), 2);
        assert_eq!(uncached.nonzero_conditions.len(), 1);
        assert_ne!(uncached.terms[0].tag, uncached.terms[1].tag);
        let directory = root.join(mode);
        let cold = OrderedStepCache::open(&directory, binding.clone(), Default::default()).unwrap();
        let first = library.reduce(request(Some(Arc::clone(&cold)))).unwrap();
        let progress = &first.statistics.progress;
        assert!(progress.processed_keys > 0);
        assert_eq!(progress.step_cache_hits, 0);
        assert_eq!(progress.step_cache_misses, progress.processed_keys);
        let saved = cold.save().unwrap();
        assert!(saved.records > 0);
        let warm = OrderedStepCache::open(&directory, binding, Default::default()).unwrap();
        let second = library.reduce(request(Some(warm))).unwrap();
        let warm_progress = &second.statistics.progress;
        assert!(warm_progress.step_cache_hits > 0);
        assert_eq!(warm_progress.step_cache_hits, warm_progress.processed_keys);
        assert_eq!(warm_progress.step_cache_misses, 0);
        for output in [&first, &second] {
            assert_eq!(output.terms, uncached.terms);
            assert_eq!(output.nonzero_conditions, uncached.nonzero_conditions);
            assert_eq!(output.dimension, uncached.dimension);
        }
        let terms: Vec<_> = second
            .terms
            .iter()
            .map(|term| {
                let mut tag = Vec::new();
                term.tag.encode_dense(&mut tag).unwrap();
                serde_json::json!({"tag": tag, "coefficient": term.coefficient.to_string()})
            })
            .collect();
        let report = serde_json::json!({
            "identity": expected_identity,
            "value": {"dimension": second.dimension, "terms": terms,
                "conditions": second.nonzero_conditions.iter().map(ToString::to_string).collect::<Vec<_>>()},
            "cold_misses": progress.step_cache_misses,
            "warm_hits": warm_progress.step_cache_hits,
            "warm_misses": warm_progress.step_cache_misses,
            "saved_records": saved.records,
        });
        std::fs::write(
            root.join(format!("{mode}.json")),
            serde_json::to_vec_pretty(&report).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn known_zero_cache_roundtrip_and_mode_isolation() {
        let keep = std::env::var_os("RUSTRED_TEST_PRUNING_CACHE_ROOT");
        let root = keep
            .clone()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::env::temp_dir().join(format!("rustred-pruning-cache-{}", std::process::id()))
            });
        std::fs::create_dir_all(&root).unwrap();
        let executable = std::env::current_exe().unwrap();
        for action in ["roundtrip", "reject-other"] {
            for on in [false, true] {
                let mut child = std::process::Command::new(&executable);
                child
                    .args([
                        "--exact",
                        "propagator::engine::tests::known_zero_cache_fixture_process",
                        "--nocapture",
                    ])
                    .env("RUSTRED_TEST_PRUNING_CACHE_ACTION", action)
                    .env("RUSTRED_TEST_PRUNING_CACHE_ROOT", &root)
                    .env("RUSTRED_ORDERED_ADJOINT_TAIL", "off");
                if on {
                    child.env_remove("RUSTRED_P_PRUNE_ZERO_CHILDREN");
                } else {
                    child.env("RUSTRED_P_PRUNE_ZERO_CHILDREN", "0");
                }
                assert!(child.status().unwrap().success(), "{action}, pruning={on}");
            }
        }
        let off: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("off.json")).unwrap()).unwrap();
        let on: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("on.json")).unwrap()).unwrap();
        assert_eq!(off["value"], on["value"]);
        // memint1 batch 2: the staged Route's marker (the default) comes last.
        let staged = if super::route_staged_requested() {
            ",P_ROUTE_STAGED=on"
        } else {
            ""
        };
        let on_identity = on["identity"].as_str().unwrap();
        let base = on_identity.strip_suffix(staged).unwrap();
        assert_eq!(
            off["identity"].as_str().unwrap(),
            format!("{base},P_PRUNE_ZERO_CHILDREN=off{staged}")
        );
        if keep.is_none() {
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    // eng-stage: the staged route transport on one hand-checkable map.
    //
    // Source presentation 0: D1 = k1^2, D2 = k2^2, D3 = (k1-q)^2,
    // D4 = (k2-q)^2, D5 = (k1-k2)^2; owner presentation 1: E1 = k1^2,
    // E2 = k2^2, E3 = (k1-q)^2, E4 = (k2-q)^2, E5 = (k1+k2-q)^2. Sector
    // {D1, D2, D3} is routed by the identity loop map onto the owner sector
    // {E1, E2, E3}, every proper subset of which is a zero sector. With
    // q^2 = -1: D4 = E4 (1 term) and D5 = E1 + E2 + E3 + E4 - E5 + 1
    // (6 terms), so D4 is substituted first, then D5 one power at a time.
    const STAGE_SOURCE: PresentationId = PresentationId(0);
    const STAGE_OWNER: PresentationId = PresentationId(1);

    fn staged_library() -> (PLibrary, OwnerClassId) {
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let mut census = PCensus::default();
        let class = census
            .insert_class(PClassRecord {
                key: OwnerClassKey {
                    loops: 2,
                    lines: 3,
                    eps_lines: 0,
                    canonical: Arc::from(&b"stage owner"[..]),
                },
                owner: (STAGE_OWNER, 0b111),
                node: None,
                nodes: Vec::new(),
                t: 3,
                eps_lines: 0,
            })
            .unwrap();
        census.sectors.insert(
            (STAGE_SOURCE, 0b111),
            PSectorFate::Owner {
                class,
                map: SignedAffineLoopMap {
                    loops_in: 2,
                    loops_out: 2,
                    loop_linear: Box::new([1, 0, 0, 1]),
                    loop_external: Box::new([0, 0]),
                    external_sign: 1,
                },
            },
        );
        for subset in 0..0b111 {
            census
                .sectors
                .insert((STAGE_OWNER, subset), PSectorFate::Zero);
        }
        let mut builder = PLibrary::builder(context.clone(), 1..=2);
        builder
            .add_presentation(presentation(
                &context,
                0,
                2,
                &[
                    &[1, 0, 0],
                    &[0, 1, 0],
                    &[1, 0, -1],
                    &[0, 1, -1],
                    &[1, -1, 0],
                ],
            ))
            .unwrap();
        builder
            .add_presentation(presentation(
                &context,
                1,
                2,
                &[
                    &[1, 0, 0],
                    &[0, 1, 0],
                    &[1, 0, -1],
                    &[0, 1, -1],
                    &[1, 1, -1],
                ],
            ))
            .unwrap();
        builder.set_census(census).unwrap();
        builder
            .add_owner_with_program(
                POwnerSpec {
                    class,
                    lane: OwnerLane::Custom,
                    presentation: STAGE_OWNER,
                    node: None,
                    roles: LaneRoles::None,
                    edge_maps: Vec::new(),
                    payload: None,
                    custom: None,
                    terminals: Vec::new(),
                },
                OwnerProgram::Missing { ledger: 0 },
            )
            .unwrap();
        // Apply keys of the owner become named residuals under Retain.
        builder
            .declare_open_node(class, "TSTAGE", "a test owner")
            .unwrap();
        (builder.build().unwrap(), class)
    }

    fn stage_stepper<'l>(
        library: &'l PLibrary,
        engine: &'l PEngine,
        staged: bool,
        zero_pruning: Option<&'l ZeroPruningCounters>,
    ) -> PStepper<'l> {
        PStepper {
            library,
            engine,
            limits: ReductionLimits::default(),
            census: PCensusMode::OFF,
            canonical: false,
            canonical_routes: false,
            prefer_high: false,
            zero_pruning,
            warm: &[],
            staged,
            counted: false,
            retain: false,
        }
    }

    /// The children of one step of `key` (its terms, then its light
    /// children by value), each with its position.
    #[allow(clippy::mutable_key_type)]
    fn stage_children(
        stepper: &PStepper<'_>,
        key: &PKey,
        light_on: bool,
    ) -> Vec<(PKey, Coefficient)> {
        light::set(light_on);
        let step = OrderedStepper::step(stepper, key).0.unwrap();
        let mut children: Vec<(PKey, Coefficient)> = step.terms.into_iter().collect();
        for (child, handle) in OrderedStepper::take_light(stepper) {
            children.push((child, OrderedStepper::light_value(stepper, handle).unwrap()));
        }
        light::set(false);
        children
    }

    /// The Route phase of `root` as the scheduler runs it: the greatest
    /// pending (priority, key) first, children of the same phase strictly
    /// below their parent and merged before they are popped; the children of
    /// later phases (the Route step's children) with their weights.
    #[allow(clippy::mutable_key_type)]
    fn staged_route(
        stepper: &PStepper<'_>,
        root: PKey,
        light_on: bool,
    ) -> (BTreeMap<PKey, Coefficient>, usize) {
        let context = stepper.library.coefficient_context();
        let limits = ReductionLimits::default();
        let position = OrderedStepper::position(stepper, &root).unwrap();
        let phase = position.phase;
        let mut pending = BTreeMap::new();
        pending.insert((position.priority, root), context.one());
        let (mut out, mut steps) = (BTreeMap::new(), 0);
        while let Some(((priority, key), weight)) = pending.pop_last() {
            steps += 1;
            for (child, coefficient) in stage_children(stepper, &key, light_on) {
                let position = OrderedStepper::position(stepper, &child).unwrap();
                assert!(
                    position.phase > phase
                        || (position.phase == phase && position.priority < priority),
                    "{child:?} does not descend from {key:?}"
                );
                assert_eq!(position.phase == phase, matches!(child, PKey::Stage { .. }));
                let value = context
                    .try_mul(&weight, &coefficient, limits.exact_algebra)
                    .unwrap();
                if position.phase == phase {
                    merge(
                        context,
                        &limits,
                        &mut pending,
                        (position.priority, child),
                        value,
                    )
                    .unwrap();
                } else {
                    merge(context, &limits, &mut out, child, value).unwrap();
                }
            }
        }
        (out, steps)
    }

    #[test]
    #[allow(clippy::mutable_key_type)]
    fn a_staged_route_emits_the_one_step_children() {
        let (library, class) = staged_library();
        let staged_engine = PEngine::with_staging(&library, true).unwrap();
        let engine = PEngine::with_staging(&library, false).unwrap();
        let counters = ZeroPruningCounters::default();
        let context = library.coefficient_context();
        let tag = GammaTag::one();
        let tagged = GammaTag::from_pairs([(1, 2)]).unwrap();
        for pruning in [true, false] {
            let pruning = pruning.then_some(&counters);
            let one_step = stage_stepper(&library, &engine, false, pruning);
            let staged = stage_stepper(&library, &staged_engine, true, pruning);
            for tag in [&tag, &tagged] {
                for powers in [
                    [1, 1, 1, -1, -2],
                    [1, 1, 1, 0, -3],
                    [2, 1, 1, -2, -1],
                    [1, 3, 1, -2, -2],
                    [1, 1, 1, -1, 0],
                    [1, 1, 1, 0, 0],
                ] {
                    let root = engine.route_key(STAGE_SOURCE, &powers, tag).unwrap();
                    let PKey::Route { view, .. } = &root else {
                        unreachable!()
                    };
                    let expected = one_step.route_step(STAGE_SOURCE, view).unwrap().terms.into_map();
                    for light_on in [false, true] {
                        let (children, _) = staged_route(&staged, root.clone(), light_on);
                        assert_eq!(children, expected, "{powers:?} {tag:?} light {light_on}");
                    }
                }
            }
        }
        // By hand, zero pruning on: E4 (E1 + E2 + E3 + E4 - E5 + 1)^2 keeps
        // only the terms without E1, E2, E3 (each pinches a line of the owner
        // sector: zero), E4 (E4 - E5 + 1)^2.
        let staged = stage_stepper(&library, &staged_engine, true, Some(&counters));
        let root = engine
            .route_key(STAGE_SOURCE, &[1, 1, 1, -1, -2], &tag)
            .unwrap();
        let (children, steps) = staged_route(&staged, root.clone(), false);
        let apply = |powers: [i64; 5], value: i64| {
            (
                PKey::Apply {
                    class,
                    view: engine.view(&powers, &tag).unwrap(),
                },
                context.integer(value),
            )
        };
        let expected: BTreeMap<PKey, Coefficient> = [
            apply([1, 1, 1, -3, 0], 1),
            apply([1, 1, 1, -2, -1], -2),
            apply([1, 1, 1, -1, -2], 1),
            apply([1, 1, 1, -2, 0], 2),
            apply([1, 1, 1, -1, -1], -2),
            apply([1, 1, 1, -1, 0], 1),
        ]
        .into_iter()
        .collect();
        assert_eq!(children, expected);
        // The Route key (D4: one child), one intermediate (D5, first power:
        // E4, -E5, 1 kept; E1, E2, E3 dropped as hereditarily zero), three
        // intermediates for the last power.
        assert_eq!(steps, 1 + 1 + 3);
        let first = stage_children(&staged, &root, false);
        assert_eq!(first.len(), 1);
        let (stage, one) = &first[0];
        assert_eq!(one, &context.one());
        let PKey::Stage { view, .. } = stage else {
            panic!("a Stage key: {stage:?}")
        };
        // Owner powers, then the exponents of D4 and D5 left, no tag slot.
        assert_eq!(view.slots().as_slice(), [1, 1, 1, -1, 0, 0, 2]);
        assert_eq!(stage_children(&staged, stage, false).len(), 3);
        let unpruned = stage_stepper(&library, &staged_engine, true, None);
        assert_eq!(stage_children(&unpruned, stage, false).len(), 6);
        // The order inside the phase: cell, then (-(k + 1), e).
        let cell = staged_engine.routed_cell(STAGE_SOURCE, 0b111).unwrap();
        let lexicographic = |entries: &[i64]| PPriority {
            rank: 0,
            order: POrder::Lexicographic(entries.iter().copied().collect()),
        };
        assert_eq!(
            OrderedStepper::position(&staged, &root).unwrap().priority,
            lexicographic(&[i64::from(cell), i64::MAX])
        );
        assert_eq!(
            OrderedStepper::position(&staged, stage).unwrap().priority,
            lexicographic(&[i64::from(cell), -2, 2])
        );
        assert_eq!(
            OrderedStepper::position(&one_step_of(&library, &engine), &root)
                .unwrap()
                .priority,
            lexicographic(&[])
        );
        // A Route key with fewer than two numerator powers takes today's step.
        let rank_one = engine
            .route_key(STAGE_SOURCE, &[1, 1, 1, 0, -1], &tag)
            .unwrap();
        assert!(
            stage_children(&staged, &rank_one, false)
                .iter()
                .all(|(child, _)| matches!(child, PKey::Apply { .. }))
        );
    }

    fn one_step_of<'l>(library: &'l PLibrary, engine: &'l PEngine) -> PStepper<'l> {
        stage_stepper(library, engine, false, None)
    }

    #[test]
    #[allow(clippy::mutable_key_type)]
    fn stage_keys_pack_in_key_order_and_have_no_saved_form() {
        let (library, class) = staged_library();
        let engine = PEngine::with_staging(&library, true).unwrap();
        let tag = GammaTag::one();
        let stage = |cell: u32, slots: &[i64]| PKey::Stage {
            cell,
            view: PView::new(slots),
        };
        let keys = [
            engine
                .route_key(STAGE_SOURCE, &[1, 1, 1, -1, -2], &tag)
                .unwrap(),
            engine
                .route_key(STAGE_OWNER, &[1, 1, 0, 0, 0], &tag)
                .unwrap(),
            stage(0, &[1, 1, 1, -1, 0, 0, 2]),
            stage(0, &[1, 1, 1, -1, 0, 0, 1]),
            stage(7, &[1, 1, 1, -1, 0, 0, 2, 1]),
            PKey::Apply {
                class,
                view: engine.view(&[1, 1, 1, 0, 0], &tag).unwrap(),
            },
        ];
        for a in &keys {
            assert_eq!(&PKey::unpack(&a.pack()), a);
            for b in &keys {
                assert_eq!(
                    PKey::cmp_packed(&a.pack(), &b.pack()),
                    a.cmp(b),
                    "{a:?} {b:?}"
                );
                assert_eq!(a == b, a.pack() == b.pack());
            }
        }
        // Route < Stage < Apply.
        assert!(keys[1] < keys[2] && keys[2] < keys[5]);
        let mut out = Vec::new();
        for key in &keys {
            let saved = PKernel::tail_encode_stored(StoredKey::Packed(&key.pack()), &mut out);
            assert_eq!(saved, !matches!(key, PKey::Stage { .. }), "{key:?}");
            assert_eq!(PKernel::tail_encode(key, &mut Vec::new()), saved);
        }
    }

    /// The inputs of the whole-reduction tests of the staged transport.
    fn staged_inputs(library: &PLibrary) -> Vec<(PresentationId, IntegralKey, Coefficient)> {
        let context = library.coefficient_context();
        let d = context.parameter("d").unwrap();
        [
            ([1, 1, 1, -1, -2], context.one()),
            ([1, 1, 1, 0, -3], d.clone()),
            ([2, 1, 1, -2, -1], context.integer(3)),
            ([1, 3, 1, -2, -2], context.one()),
            ([1, 1, 1, -1, 0], context.integer(-2)),
            ([1, 1, 1, 0, 0], d),
        ]
        .into_iter()
        .map(|(powers, coefficient)| {
            (
                STAGE_SOURCE,
                IntegralKey::try_new(powers).unwrap(),
                coefficient,
            )
        })
        .collect()
    }

    /// One whole reduction of [`staged_inputs`] on one thread, through the
    /// scheduler and its frontier.
    #[allow(clippy::mutable_key_type)]
    fn staged_reduction(
        library: &PLibrary,
        staged: bool,
        arithmetic: OrderedWeightArithmetic,
        cache: Option<&OrderedStepCache>,
    ) -> OrderedOutput {
        let engine = PEngine::with_staging(library, staged).unwrap();
        let limits = ReductionLimits::default();
        let initial = engine
            .initial(library, staged_inputs(library), &limits)
            .unwrap();
        engine
            .run_reporting(
                library,
                initial,
                arithmetic,
                OrderedSchedulerOptions {
                    threads: 1,
                    ..Default::default()
                },
                cache,
                limits,
                None,
                true,
                &mut BTreeSet::new(),
                None,
                None,
            )
            .unwrap()
    }

    /// A whole reduction (Exact, one thread, through the scheduler and its
    /// frontier) gives the same terminals with the staged transport.
    #[test]
    #[allow(clippy::mutable_key_type)]
    fn staged_and_one_step_reductions_agree() {
        let (library, _) = staged_library();
        let exact = OrderedWeightArithmetic::Exact;
        let one_step = staged_reduction(&library, false, exact, None);
        let staged = staged_reduction(&library, true, exact, None);
        assert!(!one_step.terms.is_empty());
        assert_eq!(staged.terms, one_step.terms);
        // The staged run pops its intermediates too.
        assert!(
            staged.progress.processed_keys > one_step.progress.processed_keys,
            "{} {}",
            staged.progress.processed_keys,
            one_step.progress.processed_keys
        );
    }

    /// The tags of the handle kinds are disjoint: the step cache, which
    /// reads a handle first, takes no stage handle for one of its own, and
    /// no memo handle (local, any generation, or shared) reads as a stage
    /// handle.
    #[test]
    fn a_stage_handle_is_no_other_handle() {
        use crate::reduction::ordered_reduction::step_cache::kernel::CACHE_HANDLE;
        for negative in [false, true] {
            let stage = light::stage(u32::MAX, negative);
            assert!(light::is_stage(stage));
            assert!(!light::is_local(stage));
            assert_ne!(stage & CACHE_HANDLE, CACHE_HANDLE);
            assert_eq!(light::split(stage), (u32::MAX, negative));
            for local in [false, true] {
                assert!(!light::is_stage(light::handle(u32::MAX, negative, local)));
            }
            assert!(!light::is_stage(
                (1 << 63) | (u64::from(negative) << 62) | (1 << 61) | (0xFFFF << 40) | 0xFFFF_FFFF
            ));
        }
        assert!(!light::is_stage(CACHE_HANDLE | 0xFFFF_FFFF));
    }

    /// One whole sampled reduction of [`staged_inputs`] (one-step transport)
    /// on `threads` threads.
    #[allow(clippy::mutable_key_type)]
    fn threaded_reduction(library: &PLibrary, threads: usize) -> OrderedOutput {
        let engine = PEngine::with_staging(library, false).unwrap();
        let limits = ReductionLimits::default();
        let initial = engine
            .initial(library, staged_inputs(library), &limits)
            .unwrap();
        engine
            .run_reporting(
                library,
                initial,
                OrderedWeightArithmetic::ModularSampled(Default::default(), Default::default()),
                OrderedSchedulerOptions {
                    threads,
                    ..Default::default()
                },
                None,
                limits,
                None,
                true,
                &mut BTreeSet::new(),
                None,
                None,
            )
            .unwrap()
    }

    /// memlow1 review (fix 1): a request on several threads stops using the
    /// shared step memo before its replay only where every step task of its
    /// forward pass has joined (the journaled pass: "joined" turns its count
    /// off); on the pipelined source (journal off), whose speculative step
    /// tasks may outlive the forward pass and resolve light handles through
    /// the memo, it stays counted until its end. Both give the one-thread
    /// terminals.
    ///
    /// Ignored by default: its two-thread request makes the process-wide
    /// shared memo active, which other tests running at the same time do not
    /// expect (an uncounted stepper then meets a shared light handle). Run it
    /// alone: `cargo test -p rustred --lib only_a_joined -- --ignored`.
    #[test]
    #[ignore]
    #[allow(clippy::mutable_key_type)]
    fn only_a_joined_forward_pass_releases_the_shared_step_memo_early() {
        if !super::super::step_memo::shared_enabled_by_default() {
            return;
        }
        let (library, _) = staged_library();
        let one = threaded_reduction(&library, 1);
        assert!(!one.terms.is_empty());
        for (journal, expected) in [
            (false, vec![("finished", true)]),
            (true, vec![("finished", true), ("joined", false)]),
        ] {
            crate::reduction::test_set_journal(Some(journal));
            FORWARD_LOG.with(|log| log.borrow_mut().clear());
            let two = threaded_reduction(&library, 2);
            crate::reduction::test_set_journal(None);
            let log = FORWARD_LOG.with(|log| std::mem::take(&mut *log.borrow_mut()));
            assert_eq!(two.terms, one.terms, "journal {journal}");
            assert_eq!(log, expected, "journal {journal}");
        }
    }

    /// opcount1 (piece 8): a grouped (channel) request on two threads, made as
    /// `PLibrary::reduce_channels_per_input` makes it (two overlapping channels
    /// of the staged inputs, each with its own conditions): on the journaled
    /// pass its count on the shared step memo goes off at the joined forward
    /// pass, BEFORE the channel replays; on the pipelined source (journal off)
    /// it stays on until the request's end, as for any request there. Every
    /// channel's terminals and conditions equal the one-thread ones. Ignored
    /// by default (the shared memo is process-wide): run alone by
    /// `the_shared_memo_tests_pass_alone`.
    #[test]
    #[ignore]
    #[allow(clippy::mutable_key_type)]
    fn a_grouped_request_releases_the_shared_step_memo_at_its_joined_pass() {
        if !super::super::step_memo::shared_enabled_by_default() {
            return;
        }
        let (library, _) = staged_library();
        let grouped = |threads: usize| {
            let engine = PEngine::with_staging(&library, false).unwrap();
            let limits = ReductionLimits::default();
            let inputs = staged_inputs(&library);
            let one = library.coefficient_context().one();
            let (mut initials, mut mixed) = (Vec::new(), BTreeMap::new());
            for part in [&inputs[..3], &inputs[2..]] {
                let initial = engine.initial(&library, part.to_vec(), &limits).unwrap();
                for (key, value) in &initial {
                    if !value.is_zero() {
                        mixed.entry(key.clone()).or_insert_with(|| one.clone());
                    }
                }
                initials.push(initial);
            }
            crate::reduction::ordered_reduction::modular_channels_set(
                initials,
                vec![7, 1_000_003],
                vec![[0u8; 32]; 2],
            );
            crate::reduction::ordered_reduction::modular_channels_set_per_input(true);
            engine
                .run_reporting(
                    &library,
                    mixed,
                    OrderedWeightArithmetic::ModularSampled(Default::default(), Default::default()),
                    OrderedSchedulerOptions {
                        threads,
                        ..Default::default()
                    },
                    None,
                    limits,
                    None,
                    true,
                    &mut BTreeSet::new(),
                    None,
                    None,
                )
                .unwrap();
            let conditions =
                crate::reduction::ordered_reduction::modular_channels_take_out_conditions()
                    .unwrap();
            let terms: Vec<_> = crate::reduction::ordered_reduction::modular_channels_take_out()
                .unwrap()
                .into_iter()
                .map(|channel| channel.terms)
                .collect();
            (terms, conditions)
        };
        let one = grouped(1);
        assert_eq!(one.0.len(), 2);
        assert!(one.0.iter().all(|terms| !terms.is_empty()));
        for (journal, expected) in [
            (false, vec![("finished", true)]),
            (true, vec![("finished", true), ("joined", false)]),
        ] {
            crate::reduction::test_set_journal(Some(journal));
            FORWARD_LOG.with(|log| log.borrow_mut().clear());
            let two = grouped(2);
            crate::reduction::test_set_journal(None);
            let log = FORWARD_LOG.with(|log| std::mem::take(&mut *log.borrow_mut()));
            assert_eq!(two, one, "journal {journal}");
            assert_eq!(log, expected, "journal {journal}");
        }
    }

    /// memlow1 (review should-fix 1): on the pipelined source (journal off) a
    /// speculative window that took shared-memo light handles may resolve them
    /// after `forward_finished` (a stray the scheduler never waits for). The
    /// handles light prestaging took are resolved again right after
    /// `forward_finished`: with review fix 1 the request stays counted until its
    /// end, so every one resolves and the terminals equal the one-thread ones;
    /// with the release point before the fix (the memo ends in
    /// `forward_finished`) handles no longer resolve, which in a real stray
    /// panics ("a light handle names a memo coefficient"). Ignored by default
    /// (the shared memo is process-wide): run alone, as
    /// `the_shared_memo_tests_pass_alone` does.
    #[test]
    #[ignore]
    #[allow(clippy::mutable_key_type)]
    fn a_light_handle_held_across_forward_finished_still_resolves() {
        use crate::reduction::light_capture;
        if !super::super::step_memo::shared_enabled_by_default() {
            return;
        }
        let (library, _) = staged_library();
        let one = threaded_reduction(&library, 1);
        assert!(!one.terms.is_empty());
        crate::reduction::test_set_journal(Some(false));
        light_capture::arm(false);
        let two = threaded_reduction(&library, 2);
        let (captured, resolved, unresolved) = light_capture::disarm();
        assert_eq!(two.terms, one.terms);
        assert!(
            captured > 0,
            "no shared light handle was taken by light prestaging"
        );
        assert_eq!((resolved, unresolved), (captured, 0), "fixed release point");
        light_capture::arm(true);
        let old = threaded_reduction(&library, 2);
        let (captured_old, _, unresolved_old) = light_capture::disarm();
        crate::reduction::test_set_journal(None);
        assert_eq!(old.terms, one.terms);
        assert!(captured_old > 0);
        assert!(
            unresolved_old > 0,
            "the release point before fix 1 kept every handle valid"
        );
    }

    /// The process-wide shared-memo tests, each run alone in a child process
    /// of this test binary (so that they run in the default test run).
    #[test]
    fn the_shared_memo_tests_pass_alone() {
        for name in [
            "propagator::engine::tests::only_a_joined_forward_pass_releases_the_shared_step_memo_early",
            "propagator::engine::tests::a_light_handle_held_across_forward_finished_still_resolves",
            "propagator::engine::tests::a_grouped_request_releases_the_shared_step_memo_at_its_joined_pass",
        ] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", name, "--test-threads", "1"])
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{name}: {stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    /// With a step cache attached and light children on (modular arithmetic,
    /// one thread) the staged transport gives the terminals of the one-step
    /// reduction, on a cold cache and again on the warm one.
    #[test]
    #[allow(clippy::mutable_key_type)]
    fn staged_reductions_agree_with_a_step_cache() {
        let (library, _) = staged_library();
        let modular =
            || OrderedWeightArithmetic::ModularSampled(Default::default(), Default::default());
        let exact = staged_reduction(&library, false, OrderedWeightArithmetic::Exact, None);
        let one_step = staged_reduction(&library, false, modular(), None);
        assert!(!one_step.terms.is_empty());
        assert_eq!(one_step.terms, exact.terms);
        let cache =
            OrderedStepCache::in_memory(library.step_cache_binding().unwrap(), Default::default());
        let cold = staged_reduction(&library, true, modular(), Some(&cache));
        assert_eq!(cold.terms, one_step.terms);
        assert!(cold.progress.step_cache_misses > 0);
        let warm = staged_reduction(&library, true, modular(), Some(&cache));
        assert_eq!(warm.terms, one_step.terms);
        assert!(warm.progress.step_cache_hits > 0);
        // A cache filled by the one-step transport serves the staged one too.
        let other =
            OrderedStepCache::in_memory(library.step_cache_binding().unwrap(), Default::default());
        let filled = staged_reduction(&library, false, modular(), Some(&other));
        assert_eq!(filled.terms, one_step.terms);
        let mixed = staged_reduction(&library, true, modular(), Some(&other));
        assert_eq!(mixed.terms, one_step.terms);
    }
}
