//! `PLibrary`, its builder and the reduction request (types and builder:
//! M2-I0 rr-iface; reduce, step-cache binding and onto-masters bodies:
//! M2-T6 rr-plib).
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::algebra::{Coefficient, CoefficientContext};
use crate::family::IntegralKey;
use crate::reduction::{
    OrderedPhaseEvent, OrderedSchedulerOptions, OrderedStepCache, OrderedStepCacheAdapter,
    OrderedStepCacheBinding, OrderedWeightArithmetic, ReductionError, ReductionLimits,
    ReductionStatistics, TadicSeries, TadicVariants, add_series, coefficient_valuation,
    scale_series,
};
use crate::solver::{CandidateOrderedReductionProgress, UnresolvedPolicy};

use super::census::{PCensus, PClassRecord, PSectorFate};
use super::census_compact::{CensusFate, CompactCensus};
use super::chunking::{
    Chunk, ChunkProbe, PChunkGuards, PChunkRefusal, PChunkReport, PChunking, PlanKey,
};
use super::custom::PRuleOrder;
use super::engine::{PEngine, merge};
use super::error::{PError, PRequestContext, PRequestInput};
use super::lane::{LaneRoles, OwnerLane};
use super::payload_cache::PProgramBudget;
use super::presentation::{EdgeMap, Presentation, PresentationKind, verify_edge_map};
use super::programs::{CustomPayloadRef, lane_program};
use super::saved_orbits::PSavedOrbits;
use super::saved_routes::PSavedRoutes;
use super::step::PLaneStep;
use super::tag::GammaTag;
use super::terminal::PTerminalCodec;
use super::topology::{Dag, NodeInfo};
use super::{
    NodeIndex, OwnerClassId, P_ORBIT_CANON_DEFAULT, P_ORBIT_CANON_VERSION,
    P_ORBIT_CANON_WITH_SAVED_ORBITS, PTerminalId, PresentationId, p_versions,
};

/// Known-zero child pruning at emission (Astra AR5; ON by default since M5
/// batch 4, `RUSTRED_P_PRUNE_ZERO_CHILDREN=0`/`off`/`false` disables): a
/// routed child whose sector the census proves zero is dropped where the
/// step emits it instead of being merged into the frontier and routed to
/// nothing. One process-wide snapshot, shared by the cache identity and every
/// request: changing the environment after first use cannot change step
/// semantics under an already-created cache binding.
pub(super) fn prune_zero_children_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("RUSTRED_P_PRUNE_ZERO_CHILDREN").as_deref(),
            Ok("0" | "off" | "false")
        )
    })
}

/// Whether a request prints its pruning counters on stderr
/// (`rustred.p-zero-pruning.v1`): only when the switch is set explicitly.
pub(super) fn prune_zero_children_reported() -> bool {
    std::env::var("RUSTRED_P_PRUNE_ZERO_CHILDREN").is_ok_and(|value| value == "1")
}

#[derive(Clone)]
pub enum OwnerProgram {
    Lane(Arc<dyn PLaneStep>),
    Missing { ledger: u32 },
}

impl fmt::Debug for OwnerProgram {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lane(step) => write!(formatter, "Lane({:?})", step.lane()),
            Self::Missing { ledger } => write!(formatter, "Missing {{ ledger: {ledger} }}"),
        }
    }
}

/// What a Custom owner records: the LP master count, its residuals, the
/// two-sided axes and the raw charts of the payload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CustomOwnerMeta {
    pub lp_count: u32,
    pub residuals: u32,
    pub two_sided_axes: u64,
    pub charts: Vec<u64>,
}

/// One owner: everything needed to rebuild its program.
#[derive(Clone, Debug)]
pub struct POwnerSpec {
    pub class: OwnerClassId,
    pub lane: OwnerLane,
    pub presentation: PresentationId,
    pub node: Option<NodeIndex>,
    pub roles: LaneRoles,
    /// Indices into the library's edge maps.
    pub edge_maps: Vec<usize>,
    pub payload: Option<CustomPayloadRef>,
    pub custom: Option<CustomOwnerMeta>,
    pub terminals: Vec<PTerminalId>,
}

/// An owner with its program, built on first use.
#[derive(Debug)]
pub struct POwner {
    pub spec: POwnerSpec,
    program: super::memo::Memo<OwnerProgram>,
    /// readpath-12: the box node that the provenance prefix of this owner's
    /// Custom payload names (`None`: not boxed), kept from the first read
    /// that succeeds ([`Self::payload_boxed_node`]).
    payload_boxed: OnceLock<Option<String>>,
}

impl POwner {
    fn new(spec: POwnerSpec) -> Self {
        Self {
            spec,
            program: super::memo::Memo::new(),
            payload_boxed: OnceLock::new(),
        }
    }

    /// An owner whose program is `program`, for tests and fake lanes.
    fn seeded(spec: POwnerSpec, program: OwnerProgram) -> Self {
        Self {
            spec,
            program: super::memo::Memo::from(Ok(program)),
            payload_boxed: OnceLock::new(),
        }
    }

    /// readpath-12: the box node of this owner's own payload
    /// ([`super::custom::custom_payload_boxed_node`]; `None` without a
    /// payload or for a payload that is not boxed). The payload is read and
    /// decoded on the first call that succeeds; the node is then kept with
    /// this owner, so later calls read nothing. It cannot go stale: the
    /// payload of an owner is fixed when the library is built (no method
    /// changes an owner's `spec` afterwards), a payload file must give the
    /// digest of its first read on every read (`PPayloadFile::read`), and the
    /// node is a pure function of those bytes. A failed read is not kept: the
    /// next call reads again and fails or succeeds as before. After the first
    /// call that succeeds, a payload file changed or removed later is not
    /// noticed here (naming reads nothing any more); values stay safe, because
    /// every read that builds a value (the owner's program) still checks the
    /// digest of the first read.
    fn payload_boxed_node(&self) -> Result<Option<String>, PError> {
        if let Some(node) = self.payload_boxed.get() {
            return Ok(node.clone());
        }
        let Some(payload) = &self.spec.payload else {
            return Ok(None);
        };
        let node =
            super::custom::custom_payload_boxed_node(&payload.bytes()?)?.map(|record| record.node);
        Ok(self.payload_boxed.get_or_init(|| node).clone())
    }

    /// The program if it is already built (never builds it).
    pub fn loaded_program(&self) -> Option<&OwnerProgram> {
        self.program.get().and_then(|program| program.as_ref().ok())
    }

    /// The owner's program: the seeded one, or built once through [`lane_program`].
    pub fn program(&self, library: &PLibrary) -> Result<&OwnerProgram, PError> {
        self.program.get_or_init(|| {
            // b7-schemeload: RUSTRED_P_PROGRAM_TIMING=1 prints every
            // program build (lane, owner, seconds) on stderr.
            static TIMING: OnceLock<bool> = OnceLock::new();
            if !*TIMING
                .get_or_init(|| std::env::var("RUSTRED_P_PROGRAM_TIMING").is_ok_and(|v| v == "1"))
            {
                return lane_program(library, &self.spec);
            }
            let started = std::time::Instant::now();
            let program = lane_program(library, &self.spec);
            eprintln!(
                "p program {:?} owner {:016x}: {:.3} s",
                self.spec.lane,
                self.spec.class.0,
                started.elapsed().as_secs_f64()
            );
            program
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PTerminal {
    /// The trivial node, id 0.
    Unit,
    Residual {
        owner: OwnerClassId,
        key: IntegralKey,
    },
}

/// Maps a terminal onto the basis (M2-T9 implements, M2-T6 calls it in
/// `onto_masters`).
pub trait PBasisMap: Send + Sync {
    fn map(&self, terminal: PTerminalId, tag: &GammaTag) -> Result<Vec<PTerm>, PError>;
}

/// Caller-thread phase inspection; an error stops the request with that error.
pub trait PInspector {
    fn inspect(&mut self, event: &OrderedPhaseEvent<'_>) -> Result<(), PError>;
    /// The opt-in path census of the request (M5 R0 WP0,
    /// [`PPathCensus`](super::path_census::PPathCensus)); `None`, the
    /// default, keeps it off. Asked once, when the request starts: a request
    /// whose inspector returns `None` then records nothing.
    fn path_census(&mut self) -> Option<&mut super::path_census::PPathCensus> {
        None
    }
}

impl<F> PInspector for F
where
    F: FnMut(&OrderedPhaseEvent<'_>) -> Result<(), PError>,
{
    fn inspect(&mut self, event: &OrderedPhaseEvent<'_>) -> Result<(), PError> {
        self(event)
    }
}

pub struct PReductionRequest<'a> {
    pub inputs: Vec<(PresentationId, IntegralKey, Coefficient)>,
    pub arithmetic: OrderedWeightArithmetic,
    pub scheduler: OrderedSchedulerOptions,
    pub step_cache: Option<Arc<OrderedStepCache>>,
    pub uncovered: PUncoveredPolicy,
    pub onto_masters: bool,
    pub limits: ReductionLimits,
    pub inspector: Option<&'a mut dyn PInspector>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PUncoveredPolicy {
    /// A key no rule covers is the request's typed error (the default).
    #[default]
    Reject,
    /// vk5l WP1 (plan VK5L §3.2, decision Q9), the vacuum path's Retain
    /// mirror: a key the library cannot reduce ([`PError::Uncovered`],
    /// [`PError::OutsideBox`], [`PError::OutsideCertifiedSet`],
    /// [`PError::NodeNotClosed`]) stays in the result as a residual terminal
    /// ([`PBasis::Residual`]; [`PLibrary::residual_terminal`] names it and
    /// gives the refusal in [`PResidualTerminal::retained`]). Never a master,
    /// never a value. A Retain request uses no step cache (a retained
    /// terminal's id is local to the process) and skips the early box check.
    Retain,
}

/// A Masters.prc name, e.g. `no`, `t105`.
pub type PMasterName = String;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PBasis {
    Unit,
    Master(PMasterName),
    Residual(PTerminalId),
}

/// [`PLibrary::residual_terminal`]: a residual terminal as a consumer names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PResidualTerminal {
    /// The boxed node (`T162`) or the owner presentation's family name.
    pub node: String,
    /// The key in the owner presentation's slots.
    pub key: IntegralKey,
    /// A terminal of a BOXED node: an unknown integral, never evaluated.
    pub boxed: bool,
    /// vk5l WP1: a key kept by [`PUncoveredPolicy::Retain`]: the refusal
    /// it would have been (`None` for a terminal of the library).
    pub retained: Option<PError>,
}

/// vk5l WP1: a node the package declares not closed (no table, e.g. T266):
/// a key reaching its owner is [`PError::NodeNotClosed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct POpenNode {
    pub node: String,
    pub status: String,
}

/// vk5l WP1: the keys retained by Retain requests of one library, ids after
/// the library's terminals (process-local, never persisted).
#[derive(Debug, Default)]
struct PRetained {
    ids: BTreeMap<(OwnerClassId, IntegralKey), PTerminalId>,
    records: Vec<(OwnerClassId, IntegralKey, PError)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PTerm {
    pub basis: PBasis,
    pub tag: GammaTag,
    pub coefficient: Coefficient,
}

/// Work counters of one reduction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PStatistics {
    pub work: ReductionStatistics,
    pub progress: CandidateOrderedReductionProgress,
}

/// helper-vh2: one output of a t-adic reduction modulo one prime: the
/// Laurent series in `t = d - d0` of the coefficient of `basis` (with `tag`),
/// modulo the prime, through its precision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PTadicTerm {
    pub basis: PBasis,
    pub tag: GammaTag,
    pub series: TadicSeries,
}

/// helper-vh2: the outputs of a t-adic reduction modulo one prime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PTadicImage {
    pub prime: u64,
    /// helper-vh2 B3: the seed of the prime and the weight vector replayed
    /// (index into [`PTadicVariants::weight_vectors`]; 0 without vectors).
    pub seed: u64,
    pub vector: usize,
    pub terms: Vec<PTadicTerm>,
}

/// helper-vh2 B3: what ONE recording of a t-adic request is replayed for.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PTadicVariants {
    /// Seeds (prime streams and erasure-check points); empty: the
    /// arithmetic's own seed.
    pub seeds: Vec<u64>,
    /// Weight vectors, each with one exact CONSTANT weight per request input
    /// (in input order). Non-empty: the request is recorded once with random
    /// marker weights (its own weights are ignored) and replayed per vector.
    pub weight_vectors: Vec<Vec<Coefficient>>,
}

/// helper-vh2: result of [`PLibrary::reduce_tadic`]: the same terms as
/// [`PLibrary::reduce`] (bases and tags), each as a truncated Laurent series
/// at `d0` modulo every prime instead of an exact rational function. Every
/// series reaches the absolute precision `order` (the library raises the
/// terminal targets by the poles of its basis rows); `TadicSeries::precision`
/// states it per term.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PTadicReduction {
    pub dimension: i64,
    pub d0: i64,
    pub order: i32,
    pub images: Vec<PTadicImage>,
    pub nonzero_conditions: Vec<Coefficient>,
    pub statistics: PStatistics,
    pub outside_certified: Vec<POutsideKey>,
    pub relation_cache: super::relation_entries::RelationCacheStatistics,
    /// helper-vh2 B3: the marker weights the request was recorded with (one
    /// per input, in input order; empty without weight vectors).
    pub recording_markers: Vec<u64>,
}

/// helper-vh2 B3: seed of the recording markers (a fixed stream: the marker
/// values are part of the trace digest).
const TADIC_MARKER_SEED: u64 = 0x6d61_726b_6572_7376;

/// The exact integer value of a constant integer coefficient.
fn constant_integer(coefficient: &Coefficient) -> Option<symbolica::domains::integer::Integer> {
    use symbolica::domains::integer::Integer;
    if !coefficient.numerator.is_constant() || !coefficient.denominator.is_constant() {
        return None;
    }
    let numerator = coefficient
        .numerator
        .coefficients
        .first()
        .cloned()
        .unwrap_or(Integer::zero());
    let denominator = coefficient.denominator.coefficients.first().cloned()?;
    (denominator == Integer::one()).then_some(numerator)
}

/// The exact constant rational `(numerator, denominator)` of a coefficient.
fn constant_rational(
    coefficient: &Coefficient,
) -> Option<(
    symbolica::domains::integer::Integer,
    symbolica::domains::integer::Integer,
)> {
    use symbolica::domains::integer::Integer;
    if !coefficient.numerator.is_constant() || !coefficient.denominator.is_constant() {
        return None;
    }
    let numerator = coefficient
        .numerator
        .coefficients
        .first()
        .cloned()
        .unwrap_or(Integer::zero());
    let denominator = coefficient.denominator.coefficients.first().cloned()?;
    Some((numerator, denominator))
}

/// One engine run of a request (shared by `reduce` and `reduce_tadic`).
struct PRun<'s> {
    loops: u8,
    engine: &'s PEngine,
    output: crate::reduction::ordered_reduction::OrderedOutput,
    outside: BTreeSet<POutsideKey>,
    cache_before: super::relation_entries::RelationCacheStatistics,
    /// helper-vh2 B3: recording marker weights (weight vectors only).
    markers: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PReduction {
    pub dimension: i64,
    pub terms: Vec<PTerm>,
    pub nonzero_conditions: Vec<Coefficient>,
    pub statistics: PStatistics,
    /// vk5l WP2: the keys of boxed nodes OUTSIDE their certified sets that
    /// this request reduced at run time (rules, then recipe families at the
    /// key); empty when every key stayed inside. Sorted.
    pub outside_certified: Vec<POutsideKey>,
    /// vk5l WP2: the relation caches during this request (process-wide
    /// counters before / after: approximate when requests run concurrently).
    pub relation_cache: super::relation_entries::RelationCacheStatistics,
}

/// vk5l WP2: one key of a boxed node outside its certified set, reduced at
/// run time.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct POutsideKey {
    pub node: String,
    pub presentation: PresentationId,
    pub powers: Vec<i64>,
}

/// pbatch1 R1: the outcome of [`PLibrary::try_reduce_channels`]: ONE joint
/// run of the channel replay, never a retry.
#[derive(Clone, Debug, PartialEq)]
pub enum PChannelOutcome {
    /// The joint run gave every channel's result.
    Replayed(PChannelReplay),
    /// The joint route cannot give this call's results; a reduction of each
    /// channel alone can (or meets that channel's own error). Nothing of the
    /// call is kept.
    Declined { reason: PChannelDecline },
}

/// pbatch1 R1: the results of a joint run, one per channel in the call's
/// order, and the figures of the run.
#[derive(Clone, Debug, PartialEq)]
pub struct PChannelReplay {
    pub results: Vec<PChannelResult>,
    /// Keys of the mixed recording: the union of the channels' nonzero keys
    /// after the engine's merge of their inputs.
    pub union_keys: usize,
    /// Wall seconds of the joint walk (the recording over the mix) and of
    /// the per-input probe pass that derives each channel's guards (0 without
    /// `per_input`).
    pub walk_seconds: f64,
    pub guard_seconds: f64,
}

/// pbatch1 R1: one channel's result of a joint run.
#[derive(Clone, Debug, PartialEq)]
pub struct PChannelResult {
    /// Echo: the channel's position in the call.
    pub channel: usize,
    /// Echo: [`p_inputs_digest`] of the channel's inputs, computed when they
    /// were taken in and carried with the channel's terms through the replay.
    pub inputs_digest: PInputsDigest,
    /// Its terms, its conditions (its own with `per_input`, else the joint
    /// ones); work counters, outside keys and relation-cache figures are the
    /// joint run's (as [`PLibrary::reduce_channels`] gives them).
    pub reduction: PReduction,
    /// Wall seconds of its slice, compaction and replay; its replayed points,
    /// trace operations and lifted primes.
    pub replay_seconds: f64,
    pub points: usize,
    pub ops: usize,
    pub primes: usize,
}

/// pbatch1 R1: why a joint run declined, exactly these five (BUILD_SPEC §3
/// R1 (2)); every other failure of [`PLibrary::try_reduce_channels`] is an
/// `Err`. `channel`: the channel it was met in, when one is known.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PChannelDecline {
    /// A channel's nonzero input is not an input of the mixed recording.
    InputVanishedInMix { channel: Option<usize> },
    /// A mixed input vanishes at both probe points of the recording: the
    /// channels cancel there (exactly, or by the mix weights).
    MixVanishesAtProbes,
    /// Per-channel conditions (`per_input`) with the adjoint tail
    /// (`RUSTRED_ORDERED_ADJOINT_TAIL`) on.
    AdjointTail,
    /// Per-input mode met keys of boxed nodes outside their certified sets:
    /// the joint run cannot tell their channels (each channel alone can).
    OutsideCertified { keys: Vec<POutsideKey> },
    /// An erasure of the mixed recording does not hold for a channel: found
    /// by the per-input guard pass, or (`replay`) at a point of the channel's
    /// replay (its `Cancel` check).
    MixErasureFails {
        channel: Option<usize>,
        replay: bool,
    },
}

impl PChannelDecline {
    fn from_modular(
        decline: crate::reduction::ordered_reduction::ModularChannelDecline,
        channel: Option<usize>,
    ) -> Self {
        use crate::reduction::ordered_reduction::ModularChannelDecline as M;
        match decline {
            M::AdjointTail => Self::AdjointTail,
            M::InputVanishedInMix => Self::InputVanishedInMix { channel },
            M::MixVanishesAtProbes => Self::MixVanishesAtProbes,
            M::MixErasureFails { replay } => Self::MixErasureFails { channel, replay },
        }
    }

    /// A stable short name (logs, census details).
    pub fn code(&self) -> &'static str {
        match self {
            Self::InputVanishedInMix { .. } => "input_vanished_in_mix",
            Self::MixVanishesAtProbes => "mix_vanishes_at_probes",
            Self::AdjointTail => "adjoint_tail",
            Self::OutsideCertified { .. } => "outside_certified",
            Self::MixErasureFails { .. } => "mix_erasure_fails",
        }
    }

    /// The channel the decline was met in, when one is known.
    pub fn channel(&self) -> Option<usize> {
        match self {
            Self::InputVanishedInMix { channel } | Self::MixErasureFails { channel, .. } => {
                *channel
            }
            _ => None,
        }
    }
}

impl fmt::Display for PChannelDecline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self {
            Self::InputVanishedInMix { .. } => "a channel input vanished in the mix".to_owned(),
            Self::MixVanishesAtProbes => "a mixed input vanishes at every probe point".to_owned(),
            Self::AdjointTail => "per-channel conditions with the adjoint tail".to_owned(),
            Self::OutsideCertified { keys } => format!(
                "{} key(s) outside a certified set were met in per-input mode",
                keys.len()
            ),
            Self::MixErasureFails { replay: false, .. } => {
                "an erasure of the mix does not hold for a channel (guard pass)".to_owned()
            }
            Self::MixErasureFails { replay: true, .. } => {
                "an erasure of the mix does not hold for a channel (replay)".to_owned()
            }
        };
        match self.channel() {
            Some(channel) => write!(f, "{} ({what}; channel {channel})", self.code()),
            None => write!(f, "{} ({what})", self.code()),
        }
    }
}

/// A failure of the joint run: the error, and the decline it is (if any).
struct PJointFailure {
    error: PError,
    decline: Option<PChannelDecline>,
}

impl From<PError> for PJointFailure {
    fn from(error: PError) -> Self {
        Self {
            error,
            decline: None,
        }
    }
}

/// pbatch1 R1: the version line that opens every [`p_inputs_digest`].
pub const P_INPUTS_DIGEST_VERSION: &str = "rustred.p-inputs-digest.v1";

/// pbatch1 R1: a blake3 digest of one right-hand side's inputs.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PInputsDigest(pub [u8; 32]);

impl PInputsDigest {
    /// Lowercase hexadecimal, 64 characters.
    pub fn to_hex(&self) -> String {
        blake3::Hash::from_bytes(self.0).to_hex().to_string()
    }
}

impl fmt::Display for PInputsDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for PInputsDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PInputsDigest({})", self.to_hex())
    }
}

/// pbatch1 R1: blake3 of one right-hand side's inputs IN ORDER. Bytes:
/// [`P_INPUTS_DIGEST_VERSION`], `\n`, the input count (u64 LE); per input the
/// presentation id (u32 LE), the power count (u32 LE) and each power (i64
/// LE), then the coefficient's numerator and denominator, each as its
/// variable count (u32 LE), term count (u64 LE), every exponent (u16 LE, in
/// the polynomial's term order) and every integer coefficient as signed
/// decimal text with its length (u32 LE). The same inputs in another order,
/// or with another coefficient, give another digest. This is the echo of
/// [`PLibrary::try_reduce_channels`]: a caller computes it over the inputs it
/// puts in channel `j` and compares it with result `j`'s.
pub fn p_inputs_digest(inputs: &[(PresentationId, IntegralKey, Coefficient)]) -> PInputsDigest {
    let mut hasher = blake3::Hasher::new();
    p_inputs_stream(&mut hasher, inputs);
    PInputsDigest(*hasher.finalize().as_bytes())
}

/// pbatch1 B2: the bytes [`p_inputs_digest`] hashes (its "input stream"),
/// fed to `hasher`; route (B)'s `rhs_digest` ends with the same bytes.
pub(crate) fn p_inputs_stream(
    hasher: &mut blake3::Hasher,
    inputs: &[(PresentationId, IntegralKey, Coefficient)],
) {
    hasher.update(P_INPUTS_DIGEST_VERSION.as_bytes());
    hasher.update(b"\n");
    hasher.update(&(inputs.len() as u64).to_le_bytes());
    let mut text = String::new();
    let mut polynomial =
        |hasher: &mut blake3::Hasher, polynomial: &crate::algebra::CoefficientPolynomial| {
            hasher.update(&(polynomial.nvars() as u32).to_le_bytes());
            hasher.update(&(polynomial.coefficients.len() as u64).to_le_bytes());
            for exponent in &polynomial.exponents {
                hasher.update(&exponent.to_le_bytes());
            }
            for coefficient in &polynomial.coefficients {
                use std::fmt::Write as _;
                text.clear();
                let _ = write!(text, "{coefficient}");
                hasher.update(&(text.len() as u32).to_le_bytes());
                hasher.update(text.as_bytes());
            }
        };
    for (presentation, key, coefficient) in inputs {
        hasher.update(&presentation.0.to_le_bytes());
        let powers = key.powers();
        hasher.update(&(powers.len() as u32).to_le_bytes());
        for power in powers {
            hasher.update(&power.to_le_bytes());
        }
        polynomial(hasher, &coefficient.numerator);
        polynomial(hasher, &coefficient.denominator);
    }
}

/// One library program: presentations, census, owners, edge maps and
/// terminals of one release scope. Non-generic: keys have the presentation's
/// own arity (plan M2 section 3.6).
pub struct PLibrary {
    context: CoefficientContext,
    scope: RangeInclusive<u8>,
    presentations: Vec<Arc<Presentation>>,
    tops: BTreeMap<String, PresentationId>,
    owners: BTreeMap<OwnerClassId, POwner>,
    /// memlow2: the census in its compact form ([`CompactCensus`]); the full
    /// [`PCensus`] is built from it on the first [`PLibrary::census`] call.
    census: Arc<CompactCensus>,
    census_full: std::sync::OnceLock<PCensus>,
    topology: Option<Arc<Dag>>,
    edge_maps: Vec<EdgeMap>,
    terminals: Vec<PTerminal>,
    basis_map: Option<Arc<dyn PBasisMap>>,
    /// owner1 (r5): extra residual terminals mapped onto the original ones
    /// before any output names them ([`super::terminal_map`]).
    terminal_map: Option<Arc<super::terminal_map::PTerminalMap>>,
    /// p artefact v2: explicit rule orders of Custom owners and the ordering
    /// tag (`<P_ORDERING_VERSION>:<heuristic>`) that joins the identity.
    rule_orders: BTreeMap<OwnerClassId, Arc<PRuleOrder>>,
    ordering: Option<String>,
    /// p5l-library-6: the package content revision (a plain name), the last
    /// part of the identity (`,P_PACKAGE_REVISION=<name>`).
    revision: Option<String>,
    /// p artefact v2: saved route verifications, restored on a sector's first
    /// use instead of verifying its map ([`super::saved_routes`]).
    saved_routes: Option<Arc<PSavedRoutes>>,
    /// p artefact v2 (M5 batch 2): saved verified automorphism groups,
    /// restored on a sector's first canonicalised key instead of searching
    /// and authenticating them ([`super::saved_orbits`]).
    saved_orbits: Option<Arc<PSavedOrbits>>,
    /// p5l-library session 2: the memory budget of the programs of Custom
    /// owners whose payload is not held in memory ([`super::payload_cache`]).
    program_budget: Option<Arc<PProgramBudget>>,
    /// vk5l WP1: nodes declared not closed, by owner class.
    open_nodes: BTreeMap<OwnerClassId, POpenNode>,
    /// Nodes whose tables are complete only with orbit canonicalisation (the
    /// package's `orbit_required_nodes`): a request with canonicalisation off,
    /// or with such a node in `RUSTRED_P_ORBIT_OFF`, is refused.
    orbit_required: std::sync::RwLock<Vec<String>>,
    /// vk5l WP1: keys retained by Retain requests.
    retained: std::sync::Mutex<PRetained>,
    /// vk5l WP1: where the library was loaded from (a package directory),
    /// for the reproduction line of a typed refusal.
    source: OnceLock<String>,
    /// The content digest of the package it was loaded from (the loader's
    /// record of `p-content.json`), see [`Self::content_digest`].
    content: OnceLock<PContentDigest>,
    /// Batch 5 (Tier A): route (B)'s content digest of a package WITHOUT
    /// `p-content.json`, computed from its files at the first call of
    /// [`Self::computed_content_digest`] by the computer the loader set
    /// ([`Self::set_content_computer`]); never written into `content`.
    computed_content: OnceLock<Result<String, String>>,
    content_computer: OnceLock<PContentComputer>,
    engine: super::memo::Memo<PEngine>,
    /// owner1 (r5): the test-only control of the terminal map (`true`: the
    /// map is NOT applied and the identity carries the control suffix).
    terminal_map_off: AtomicBool,
    /// Orbit canonicalisation of Apply keys (M5 R0 A2); off by default
    /// (M5 batch 2: opt-in until the coordinator switches it on).
    orbit_canonicalization: AtomicBool,
    /// With it, the Route keys of routed sectors too; on by default.
    route_canonicalization: AtomicBool,
    /// The greatest exact image represents an orbit (the default), or the least.
    orbit_prefer_high: AtomicBool,
    /// b7-schemeload: the Scheme owners' stored certificates are trusted at
    /// program build (set by the package loader only, see
    /// [`super::scheme::package_trusts_scheme_certificates`]); off by default.
    scheme_certificates_trusted: AtomicBool,
    /// chunk1: the split of requests into memory-bounded chunks; `None`: not
    /// set, the environment default applies ([`PChunking::from_environment`]).
    chunking: std::sync::RwLock<Option<Option<PChunking>>>,
    /// routed-sweep: the owner classes of each presentation's sectors, read
    /// on first use by [`PLibrary::sweep_route_facts`].
    route_classes: OnceLock<super::sweep_route::PRouteClasses>,
}

impl fmt::Debug for PLibrary {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PLibrary")
            .field("scope", &self.scope)
            .field("presentations", &self.presentations.len())
            .field("owners", &self.owners.len())
            .field("terminals", &self.terminals.len())
            .finish_non_exhaustive()
    }
}

/// `RUSTRED_P_ORBIT_ROUTES=off`: canonicalise Apply keys only (on R1, T278
/// with orbits everywhere, Route canonicalisation cost +796 s through phase 8
/// and moved Route keys onto other sectors: 13.0 instead of 5.5 children per
/// Route key). Unset or anything else: Route keys too (the M5 default).
pub fn route_canonicalization_default() -> bool {
    !matches!(
        std::env::var("RUSTRED_P_ORBIT_ROUTES")
            .as_deref()
            .map(str::trim),
        Ok("0" | "off" | "no" | "false")
    )
}

/// `RUSTRED_P_ORBIT_OFF=<node>,<node>,...`: nodes (owner presentations'
/// family names, e.g. `T178`) whose keys are never canonicalised under their
/// automorphisms, while orbit canonicalisation stays on for the others (rule
/// 21: on by default, off per node where measured slower). The list joins
/// [`PLibrary::step_identity`] while canonicalisation is on.
pub fn orbit_off_nodes() -> &'static std::collections::BTreeSet<String> {
    static OFF: OnceLock<std::collections::BTreeSet<String>> = OnceLock::new();
    OFF.get_or_init(|| {
        std::env::var("RUSTRED_P_ORBIT_OFF")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

impl PLibrary {
    pub fn builder(context: CoefficientContext, scope: RangeInclusive<u8>) -> PLibraryBuilder {
        PLibraryBuilder {
            context,
            scope,
            presentations: Vec::new(),
            topology: None,
            census: None,
            owners: BTreeMap::new(),
            edge_maps: Vec::new(),
            terminals: vec![PTerminal::Unit],
            residuals: BTreeMap::new(),
            basis_map: None,
            terminal_map: None,
            rule_orders: BTreeMap::new(),
            ordering: None,
            revision: None,
            saved_routes: None,
            saved_orbits: None,
            open_nodes: BTreeMap::new(),
        }
    }

    /// The identity of this program: `"p-library:scope=<a>-<b>:"` plus every
    /// `name=value` of [`p_versions`], then `,P_FAMILIES_5L_VERSION=<v>` when
    /// the scope reaches 5 loops (M5 batch 3) and the ordering tag. No loop
    /// count, no digest. It names the
    /// library content (`library.json` records it); reduction settings such as
    /// orbit canonicalisation are not part of it, see [`Self::step_identity`].
    /// A library whose terminal map is switched off by the test-only control
    /// carries `,P_TERMINAL_MAP_CONTROL=off` after it (owner1, r5): every row,
    /// store, cache or index named by it then differs from the package's;
    /// [`Self::package_identity`] is the identity `library.json` records.
    pub fn identity(&self) -> String {
        let mut identity = self.package_identity();
        if self.terminal_map.is_some() && self.terminal_map_off.load(Ordering::Relaxed) {
            identity.push_str(super::terminal_map::P_TERMINAL_MAP_CONTROL_SUFFIX);
        }
        identity
    }

    /// The identity of the package (what `library.json` records and the loader
    /// checks): [`Self::identity`] without the test-only control's suffix.
    pub fn package_identity(&self) -> String {
        let versions: Vec<String> = p_versions()
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        let ordering = self
            .ordering
            .as_ref()
            .map_or_else(String::new, |tag| format!(",P_ORDERING_VERSION={tag}"));
        // G9 (M5 batch 3): the 5L families enter only the identity of a
        // library that reaches 5 loops; scope 1-4 identities are unchanged.
        let families_5l = if *self.scope.end() >= 5 {
            format!(",P_FAMILIES_5L_VERSION={}", super::P_FAMILIES_5L_VERSION)
        } else {
            String::new()
        };
        // owner1 (r5): a library that ships a terminal map names its format
        // version; a library without one keeps its identity byte for byte.
        let terminal_map = self.terminal_map.as_ref().map_or_else(String::new, |_| {
            format!(
                ",{}={}",
                super::terminal_map::P_TERMINAL_MAP_VERSION_KEY,
                super::terminal_map::P_TERMINAL_MAP_VERSION
            )
        });
        // p5l-library-6: the content revision of the package, last.
        let revision = self.revision.as_ref().map_or_else(String::new, |name| {
            format!(",{P_PACKAGE_REVISION_KEY}={name}")
        });
        format!(
            "p-library:scope={}-{}:{}{families_5l}{ordering}{terminal_map}{revision}",
            self.scope.start(),
            self.scope.end(),
            versions.join(",")
        )
    }

    /// The explicit rule order of the Custom owner `class` (p artefact v2),
    /// if the library has an ordering.
    pub fn rule_order(&self, class: OwnerClassId) -> Option<&PRuleOrder> {
        self.rule_orders.get(&class).map(Arc::as_ref)
    }

    /// [`Self::rule_order`], shared.
    pub fn rule_order_arc(&self, class: OwnerClassId) -> Option<Arc<PRuleOrder>> {
        self.rule_orders.get(&class).cloned()
    }

    /// The budget of the programs of Custom owners whose payload is read on
    /// use (`RUSTRED_P_PROGRAM_BUDGET_GB`, [`super::payload_cache`]).
    pub fn program_budget(&self) -> Option<&Arc<PProgramBudget>> {
        self.program_budget.as_ref()
    }

    /// helper-vh2 B3: the state this library and the CALLING thread keep
    /// between requests (counts; byte sizes only where the engine already
    /// estimates them). Request worker pools are private to a request: their
    /// threads, and so their thread-local caches, end with it.
    pub fn retained_state(&self) -> serde_json::Value {
        let programs = self
            .owners
            .values()
            .filter(|owner| owner.program.get().is_some())
            .count();
        let budget = self.program_budget.as_ref().map(|budget| {
            let stats = budget.stats();
            serde_json::json!({"limit_bytes": stats.limit_bytes, "resident_bytes": stats.resident_bytes,
                "peak_resident_bytes": stats.peak_resident_bytes, "builds": stats.builds,
                "rebuilds": stats.rebuilds, "evictions": stats.evictions})
        });
        let engine = match self.engine.get() {
            Some(Ok(engine)) => engine.retained(),
            Some(Err(_)) => serde_json::json!("failed"),
            None => serde_json::Value::Null,
        };
        let (zero_entries, zero_proofs) = super::custom::zero_certificate_cache();
        let memo = super::step_memo::counters();
        let pools = super::step_memo::thread_pools();
        let canon = super::engine::canon_cache::occupancy();
        let order = super::engine::order_cache::occupancy();
        let retained = self.retained.lock().unwrap_or_else(|e| e.into_inner());
        serde_json::json!({
            "owner_programs_built": programs,
            "owners": self.owners.len(),
            "program_budget": budget,
            "engine": engine,
            "zero_certificate_cache": {"entries": zero_entries, "proofs": zero_proofs},
            "thread": {
                "step_memo_entries": memo[2] + memo[5], "step_memo_coefficients": memo[6],
                "spent_power_vectors": pools[0], "home_polynomial_contexts": pools[1],
                "home_coefficient_contexts": pools[2],
                "prepared_insertion_weights": super::insertion::prepared_entries(),
                "canon_cache": [canon.0, canon.1], "order_cache": [order.0, order.1],
            },
            "retain_request_keys": retained.ids.len(),
            "retain_request_records": retained.records.len(),
        })
    }

    /// helper-vh2 B3: drop the state of [`Self::retained_state`] that a later
    /// request rebuilds on use: built owner programs, the program budget's
    /// unheld programs, the engine's prepared routes and orbits, the zero-proof
    /// cache and the calling thread's caches and pools. Values never depend on
    /// this state (each piece is a pure function of the library), only time.
    /// Not dropped: the library itself, the engine's scheduling tables, a
    /// caller's step cache, Retain-request keys, and each owner's kept box
    /// node (`POwner::payload_boxed`, one short string or `None` per owner,
    /// which [`Self::retained_state`] does not count either). Returns what was
    /// dropped.
    pub fn release_retained(&mut self) -> serde_json::Value {
        let mut programs = 0usize;
        for owner in self.owners.values_mut() {
            programs += usize::from(owner.program.take().is_some());
        }
        let budget_freed = self
            .program_budget
            .as_ref()
            .map_or(0, |budget| budget.release_unheld());
        let engine_cells = match self.engine.get_mut() {
            Some(Ok(engine)) => engine.release(),
            _ => 0,
        };
        let zero = super::custom::release_zero_certificate_cache();
        let prepared = super::insertion::release_prepared();
        super::step_memo::release_thread_pools();
        super::engine::canon_cache::release();
        super::engine::order_cache::release();
        super::engine::light::clear();
        serde_json::json!({"owner_programs": programs, "program_budget_bytes": budget_freed,
            "engine_cells": engine_cells, "zero_certificate_entries": zero,
            "prepared_insertion_weights": prepared})
    }

    /// The ordering tag `<P_ORDERING_VERSION>:<heuristic>` of the library's
    /// ordering (p artefact v2), part of its identity.
    pub fn ordering(&self) -> Option<&str> {
        self.ordering.as_deref()
    }

    /// p5l-library-6: the package content revision, part of the identity.
    pub fn revision(&self) -> Option<&str> {
        self.revision.as_deref()
    }

    /// The saved route verifications of this library (p artefact v2).
    pub fn saved_routes(&self) -> Option<&PSavedRoutes> {
        self.saved_routes.as_deref()
    }

    /// The saved automorphism groups of this library (p artefact v2).
    pub fn saved_orbits(&self) -> Option<&PSavedOrbits> {
        self.saved_orbits.as_deref()
    }

    /// The identity the step cache binds to: [`Self::identity`], plus
    /// `P_ORBIT_CANON_VERSION` while orbit canonicalisation is on (it changes
    /// the recorded steps; `-apply` when it stops at Apply keys), plus
    /// `P_ADJOINT_TAIL=off` while p requests run without the adjoint tail (the
    /// p profile, M5 batch 2: a cache they write has no tail table, so it is a
    /// distinct identity that a process whose p requests run the tail,
    /// `RUSTRED_ORDERED_ADJOINT_TAIL=on`, never reads), plus
    /// `P_PRUNE_ZERO_CHILDREN=off` while known-zero children are NOT pruned
    /// (pruning is the default since M5 batch 4; a cache written without it
    /// is a distinct identity), plus `P_ROUTE_STAGED=on` while the staged
    /// Route runs (the default; `RUSTRED_P_ROUTE_STAGED=0` turns it off and
    /// gives the identity of earlier caches and states). The pruning and
    /// staging settings are captured once per process, shared with requests.
    pub fn step_identity(&self) -> String {
        let mut identity = self.identity();
        if self.orbit_canonicalization() {
            let scope = match (self.route_canonicalization(), self.orbit_prefer_high()) {
                (true, true) => "",
                (false, true) => "-apply",
                (true, false) => "-least",
                (false, false) => "-apply-least",
            };
            // orbitsw: images in the domain of boxed owners; Route images in
            // their own sector unless across is asked for
            let choice = if self.route_canonicalization() && !super::engine::orbit_across_sectors()
            {
                "-sector-domain"
            } else {
                "-domain"
            };
            identity.push_str(&format!(
                ",P_ORBIT_CANON_VERSION={P_ORBIT_CANON_VERSION}{scope}{choice}"
            ));
            let off = orbit_off_nodes();
            if !off.is_empty() {
                let names: Vec<&str> = off.iter().map(String::as_str).collect();
                identity.push_str(&format!(",P_ORBIT_OFF={}", names.join("+")));
            }
        }
        if !crate::reduction::ordered_reduction::p_requests_run_the_adjoint_tail() {
            identity.push_str(",P_ADJOINT_TAIL=off");
        }
        if !prune_zero_children_enabled() {
            identity.push_str(",P_PRUNE_ZERO_CHILDREN=off");
        }
        // memint1 batch 2: the staged Route is the default; its recorded steps
        // differ from the one-step transport's, so step caches and saved states
        // (the resume identity holds this string) of the two never mix.
        if super::engine::route_staged_requested() {
            identity.push_str(",P_ROUTE_STAGED=on");
        }
        // vk5l WP2: recipe steps (boxed nodes, 5L only) are steps of their
        // Custom owners; their semantics version joins the cache binding of a
        // library that reaches 5 loops (scope 1-4 bindings unchanged).
        if *self.scope.end() >= 5 {
            identity.push_str(&format!(
                ",P_RECIPE_VERSION={}",
                super::recipes::P_RECIPE_VERSION
            ));
        }
        identity
    }

    /// Switch the orbit canonicalisation of Apply keys (M5 R0 A2) on or off
    /// for the requests that start after this call; the default is
    /// [`super::P_ORBIT_CANON_WITH_SAVED_ORBITS`] for a library with saved
    /// groups (`orbits.rrbin`), else [`super::P_ORBIT_CANON_DEFAULT`].
    /// Canonicalisation replaces an Apply key by the least of its exact images
    /// under the verified automorphisms of its owner sector (one key times
    /// `+-1`, module [`super::orbit`]), so symmetric copies merge. The values
    /// do not depend on it: each replacement is an exact identity and the
    /// decomposition onto the fixed terminals is unique. The setting changes
    /// the recorded steps, so it is part of [`Self::step_identity`] and of the step
    /// cache binding: set it before the first request that uses a cache.
    pub fn set_orbit_canonicalization(&self, on: bool) {
        self.orbit_canonicalization.store(on, Ordering::Relaxed);
    }

    /// Declare the nodes whose tables are complete only with orbit
    /// canonicalisation on (set by the package loader).
    pub fn set_orbit_required_nodes(&self, nodes: Vec<String>) {
        *self
            .orbit_required
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = nodes;
    }

    /// The nodes of [`Self::set_orbit_required_nodes`].
    pub fn orbit_required_nodes(&self) -> Vec<String> {
        self.orbit_required
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The refusal of a request that would run a node whose table needs orbit
    /// canonicalisation without it; `None` when allowed.
    pub fn orbit_requirement_refusal(&self) -> Option<PError> {
        let required = self.orbit_required_nodes();
        if required.is_empty() {
            return None;
        }
        if !self.orbit_canonicalization() {
            return Some(PError::MalformedLibrary(format!(
                "the tables of {} are complete only with orbit canonicalisation, which is off",
                required.join(", ")
            )));
        }
        let off = orbit_off_nodes();
        let named: Vec<&str> = required
            .iter()
            .filter(|node| off.contains(*node))
            .map(String::as_str)
            .collect();
        (!named.is_empty()).then(|| {
            PError::MalformedLibrary(format!(
                "RUSTRED_P_ORBIT_OFF names {}, whose tables are complete only with orbit canonicalisation",
                named.join(", ")
            ))
        })
    }

    /// Whether requests canonicalise Apply keys under owner automorphisms.
    pub fn orbit_canonicalization(&self) -> bool {
        self.orbit_canonicalization.load(Ordering::Relaxed)
    }

    /// b7-schemeload: trust the stored certificates of the embedded Scheme
    /// owners at program build instead of re-verifying them (the trust rule is
    /// [`super::scheme::certificate_check`]). The package loader sets it for a
    /// package whose identity carries this binary's
    /// `P_SCHEME_TEMPLATE_VERSION` and a `P_PACKAGE_REVISION`; no value
    /// depends on it (the verdicts are the verified ones, gate test).
    pub fn set_scheme_certificates_trusted(&self, on: bool) {
        self.scheme_certificates_trusted
            .store(on, Ordering::Relaxed);
    }

    /// Whether [`Self::set_scheme_certificates_trusted`] is on.
    pub fn scheme_certificates_trusted(&self) -> bool {
        self.scheme_certificates_trusted.load(Ordering::Relaxed)
    }

    /// chunk1: split the requests of [`Self::reduce`], [`Self::reduce_channels`]
    /// and [`Self::reduce_channels_per_input`] into memory-bounded chunks
    /// ([`super::chunking`]); `None` switches it off whatever the environment
    /// says. Without a call the environment default applies
    /// ([`PChunking::from_environment`]; off when unset).
    pub fn set_chunking(&self, chunking: Option<PChunking>) {
        *self
            .chunking
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(chunking);
    }

    /// The chunking in force ([`Self::set_chunking`], else the environment).
    /// `None` both when chunking is off and when the environment is
    /// malformed (every call then refuses): [`Self::chunking_setting`] tells
    /// them apart (CH-7).
    pub fn chunking(&self) -> Option<PChunking> {
        self.chunking
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unwrap_or_else(PChunking::from_environment)
    }

    /// The chunking a call of this library uses: a setting made with
    /// [`Self::set_chunking`] wins; otherwise the environment's, and a
    /// malformed `RUSTRED_P_CHUNK_*` value is the error every call returns
    /// (R-N12, CH-5, CH-7; [`PChunking::environment_check`]). A caller that
    /// must refuse an unbounded run reads this, not [`Self::chunking`].
    pub fn chunking_setting(&self) -> Result<Option<PChunking>, PError> {
        self.chunking_checked()
    }

    fn chunking_checked(&self) -> Result<Option<PChunking>, PError> {
        match *self
            .chunking
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            Some(setting) => Ok(setting),
            None => PChunking::environment_check()
                .map_err(|error| PError::Unsupported(format!("chunked call: {error}"))),
        }
    }

    /// With orbit canonicalisation on, canonicalise the Route keys of routed
    /// sectors as well (under the owner's automorphisms carried over by the
    /// route); default from `RUSTRED_P_ORBIT_ROUTES` (on unless `off`). Off,
    /// only Apply keys are canonicalised (step identity scope `-apply`).
    pub fn set_route_canonicalization(&self, on: bool) {
        self.route_canonicalization.store(on, Ordering::Relaxed);
    }

    /// Represent an orbit by its greatest exact image (the default) or by its
    /// least (M5 R0 A2). The lanes are not covariant under the automorphisms,
    /// so the representative changes the reduction path: the greatest image
    /// measured fewer keys and edges than the least on every 4L cell (NO2
    /// d2_r6: -17 % keys against -6 %). For a Custom or Triangle owner the
    /// order key still decides first.
    pub fn set_orbit_prefer_high(&self, on: bool) {
        self.orbit_prefer_high.store(on, Ordering::Relaxed);
    }

    /// Whether the greatest exact image represents an orbit.
    pub fn orbit_prefer_high(&self) -> bool {
        self.orbit_prefer_high.load(Ordering::Relaxed)
    }

    /// Whether canonicalisation, when on, reaches the Route keys.
    pub fn route_canonicalization(&self) -> bool {
        self.route_canonicalization.load(Ordering::Relaxed)
    }

    pub fn scope(&self) -> RangeInclusive<u8> {
        self.scope.clone()
    }

    pub fn coefficient_context(&self) -> &CoefficientContext {
        &self.context
    }

    pub fn top_presentation(&self, name: &str) -> Option<PresentationId> {
        self.tops.get(name).copied()
    }

    /// The presentation `id` of this library; ids of another library panic.
    pub fn presentation(&self, id: PresentationId) -> &Arc<Presentation> {
        &self.presentations[id.0 as usize]
    }

    pub fn presentations(&self) -> &[Arc<Presentation>] {
        &self.presentations
    }

    pub fn owner(&self, class: OwnerClassId) -> Option<&POwner> {
        self.owners.get(&class)
    }

    pub fn owners(&self) -> impl ExactSizeIterator<Item = &POwner> {
        self.owners.values()
    }

    /// The census. memlow2: built from the compact form on the first call
    /// and kept (about 150 bytes per sector: tools, tests, the verified
    /// load); a request reads [`Self::census_compact`] and
    /// [`Self::census_classes`] instead.
    pub fn census(&self) -> &PCensus {
        self.census_full.get_or_init(|| self.census.to_census())
    }

    /// memlow2: the census in its compact form.
    pub fn census_compact(&self) -> &Arc<CompactCensus> {
        &self.census
    }

    /// memlow2: the census's class records.
    pub fn census_classes(&self) -> &BTreeMap<OwnerClassId, PClassRecord> {
        self.census.classes()
    }

    pub fn topology(&self) -> Option<&Arc<Dag>> {
        self.topology.as_ref()
    }

    pub fn edge_maps(&self) -> &[EdgeMap] {
        &self.edge_maps
    }

    pub fn terminals(&self) -> &[PTerminal] {
        &self.terminals
    }

    pub fn basis_map(&self) -> Option<&Arc<dyn PBasisMap>> {
        self.basis_map.as_ref()
    }

    /// owner1 (r5): the terminal map of a package with extra residual
    /// terminals ([`super::terminal_map`]), if any.
    pub fn terminal_map(&self) -> Option<&Arc<super::terminal_map::PTerminalMap>> {
        self.terminal_map.as_ref()
    }

    /// owner1 (r5): the family name of the presentation of the owner of the
    /// residual terminal `id` and its key, from the library's records only
    /// (no payload is read); `None` for `Unit` or an unknown id.
    pub(crate) fn residual_family_and_key(&self, id: PTerminalId) -> Option<(&str, &IntegralKey)> {
        let Some(PTerminal::Residual { owner, key }) = self.terminals.get(id.0 as usize) else {
            return None;
        };
        let owner = self.owners.get(owner)?;
        Some((self.presentation(owner.spec.presentation).family.name(), key))
    }

    /// owner1 (r5): the TEST-ONLY control of the terminal map: `off = true`
    /// leaves the extra terminals in the results and adds
    /// `,P_TERMINAL_MAP_CONTROL=off` to [`Self::identity`] (so nothing written
    /// under it carries the package's identity); no effect without a map.
    /// Also set by `RUSTRED_P_TERMINAL_MAP_CONTROL=off` when the library is built.
    pub fn set_terminal_map_control(&self, off: bool) {
        if self.terminal_map.is_some() {
            self.terminal_map_off.store(off, Ordering::Relaxed);
        }
    }

    /// owner1 (r5): whether the library's terminal map is applied (a map and
    /// the test-only control not set).
    pub fn terminal_map_applied(&self) -> bool {
        self.terminal_map.is_some() && !self.terminal_map_off.load(Ordering::Relaxed)
    }

    /// owner1 (r5): the loop count of the presentation of the owner of the
    /// residual terminal `id` (`None` for `Unit` or an unknown id).
    pub(crate) fn residual_loops(&self, id: PTerminalId) -> Option<u8> {
        let Some(PTerminal::Residual { owner, .. }) = self.terminals.get(id.0 as usize) else {
            return None;
        };
        let owner = self.owners.get(owner)?;
        Some(self.presentation(owner.spec.presentation).loops)
    }

    /// owner1 (r5): raw engine terms with every extra terminal of the
    /// terminal map replaced by its row on the original terminals (raw
    /// convention, [`super::terminal_map`]); unchanged without a map or
    /// under the test-only control.
    fn expand_extra_terminals(
        &self,
        raw: Vec<(PTerminalId, GammaTag, Coefficient)>,
        limits: &ReductionLimits,
    ) -> Result<Vec<(PTerminalId, GammaTag, Coefficient)>, PError> {
        let Some(map) = self
            .terminal_map
            .as_ref()
            .filter(|_| !self.terminal_map_off.load(Ordering::Relaxed))
        else {
            return Ok(raw);
        };
        let algebra = |error| PError::Engine(ReductionError::ExactAlgebra(error));
        let mut out = Vec::with_capacity(raw.len());
        for (terminal, tag, coefficient) in raw {
            let Some(row) = map.row(terminal) else {
                out.push((terminal, tag, coefficient));
                continue;
            };
            for (target, shift, factor) in row {
                let tag = tag.add(shift);
                // A saturated exponent never leaves the engine.
                tag.encode_dense(&mut Vec::new())?;
                let value = self
                    .context
                    .try_mul(&coefficient, factor, limits.exact_algebra)
                    .map_err(algebra)?;
                out.push((*target, tag, value));
            }
        }
        Ok(out)
    }

    /// owner1 (r5): the t-adic paths do not apply the terminal map: a
    /// t-adic request that reaches an extra terminal is refused.
    fn refuse_extra_terminal_tadic(&self, terminal: PTerminalId) -> Result<(), PError> {
        if self
            .terminal_map
            .as_ref()
            .is_some_and(|map| !self.terminal_map_off.load(Ordering::Relaxed) && map.row(terminal).is_some())
        {
            return Err(PError::Unsupported(format!(
                "a t-adic request reached the extra terminal {} of the terminal map; use the exact path",
                terminal.0
            )));
        }
        Ok(())
    }

    /// t162-export: what a consumer prints for the residual terminal `id`
    /// (`None` for `Unit` or an unknown id): the node (the box record's node
    /// of a BOXED owner, else the family name of the owner's presentation),
    /// the key in that presentation's slots, and whether the owner is boxed
    /// (its terminal is an "unknown integral", not a master). Reads only the
    /// provenance prefix of a Custom owner's payload, once per owner
    /// (readpath-12: the node is kept with the owner).
    pub fn residual_terminal(&self, id: PTerminalId) -> Result<Option<PResidualTerminal>, PError> {
        let Some(PTerminal::Residual { owner, key }) = self.terminals.get(id.0 as usize) else {
            return self.retained_terminal(id);
        };
        let owner_record = self
            .owners
            .get(owner)
            .ok_or_else(|| malformed(format!("residual {} of an unknown owner", id.0)))?;
        let spec = &owner_record.spec;
        // A built program knows its box; else the payload's prefix (a lazy
        // payload is read once more, on the owner's first naming only:
        // readpath-12 keeps the node with the owner).
        let boxed = match (owner_record.program.get(), &spec.payload) {
            (Some(Ok(OwnerProgram::Lane(step))), _) => {
                step.boxed_record().map(|record| record.node.clone())
            }
            (_, Some(_)) if spec.lane == OwnerLane::Custom => owner_record.payload_boxed_node()?,
            _ => None,
        };
        Ok(Some(PResidualTerminal {
            node: boxed.clone().unwrap_or_else(|| {
                self.presentation(spec.presentation)
                    .family
                    .name()
                    .to_owned()
            }),
            key: key.clone(),
            boxed: boxed.is_some(),
            retained: None,
        }))
    }

    /// vk5l WP1: [`Self::residual_terminal`] of a key retained by a Retain
    /// request (`id` after the library's terminals).
    fn retained_terminal(&self, id: PTerminalId) -> Result<Option<PResidualTerminal>, PError> {
        let Some(index) = (id.0 as usize).checked_sub(self.terminals.len()) else {
            return Ok(None);
        };
        let retained = self.retained.lock().unwrap_or_else(|e| e.into_inner());
        let Some((class, key, refusal)) = retained.records.get(index) else {
            return Ok(None);
        };
        let node = match refusal {
            PError::OutsideBox { node, .. }
            | PError::OutsideCertifiedSet { node, .. }
            | PError::NodeNotClosed { node, .. } => node.clone(),
            _ => match self.owners.get(class) {
                Some(owner) => self
                    .presentation(owner.spec.presentation)
                    .family
                    .name()
                    .to_owned(),
                None => format!("{:016x}", class.0),
            },
        };
        Ok(Some(PResidualTerminal {
            node,
            key: key.clone(),
            boxed: matches!(
                refusal,
                PError::OutsideBox { .. } | PError::OutsideCertifiedSet { .. }
            ),
            retained: Some(refusal.clone()),
        }))
    }

    /// readpath-12: `self.residual_terminal(id)?.and_then(|t| t.retained)`
    /// without naming the terminal. A residual terminal of the library itself
    /// is never retained (its `retained` is always `None`), so its owner's
    /// payload is not read; an unknown owner is refused as by
    /// [`Self::residual_terminal`], and a retained key gives its refusal.
    pub(super) fn retained_refusal(&self, id: PTerminalId) -> Result<Option<PError>, PError> {
        if let Some(PTerminal::Residual { owner, .. }) = self.terminals.get(id.0 as usize) {
            if !self.owners.contains_key(owner) {
                return Err(malformed(format!("residual {} of an unknown owner", id.0)));
            }
            return Ok(None);
        }
        Ok(self
            .retained_terminal(id)?
            .and_then(|terminal| terminal.retained))
    }

    /// vk5l WP1: the id of a retained key (one id per (owner, key)).
    pub(crate) fn retain(
        &self,
        class: OwnerClassId,
        key: IntegralKey,
        refusal: PError,
    ) -> Result<PTerminalId, PError> {
        let mut retained = self.retained.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = retained.ids.get(&(class, key.clone())) {
            return Ok(id);
        }
        let id = u32::try_from(self.terminals.len() + retained.records.len())
            .ok()
            .filter(|&id| id < PTerminalCodec::ID_LIMIT)
            .map(PTerminalId)
            .ok_or_else(|| malformed("too many retained keys"))?;
        retained.ids.insert((class, key.clone()), id);
        retained.records.push((class, key, refusal));
        Ok(id)
    }

    /// vk5l WP1: the first terminal id without a terminal: the library's
    /// terminals, then the keys retained so far.
    pub(crate) fn terminal_limit(&self) -> usize {
        self.terminals.len()
            + self
                .retained
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .records
                .len()
    }

    /// vk5l WP1: the node `class` declares not closed.
    pub fn open_node(&self, class: OwnerClassId) -> Option<&POpenNode> {
        self.open_nodes.get(&class)
    }

    /// vk5l WP1: the nodes declared not closed.
    pub fn open_nodes(&self) -> &BTreeMap<OwnerClassId, POpenNode> {
        &self.open_nodes
    }

    /// routed-sweep: the memo of [`super::sweep_route`].
    pub(super) fn route_classes(&self) -> &OnceLock<super::sweep_route::PRouteClasses> {
        &self.route_classes
    }

    /// vk5l WP1: record where the library was loaded from (the package
    /// directory of the reproduction line); the first call wins.
    pub fn set_source(&self, source: impl Into<String>) {
        let _ = self.source.set(source.into());
    }

    /// Record the content digest of the package this library was loaded
    /// from (the package loader); the first call wins.
    pub fn set_content_digest(&self, digest: PContentDigest) {
        let _ = self.content.set(digest);
    }

    /// The content digest of the package this library was loaded from: the
    /// digest of every file that determines its presentations, ids, routes,
    /// orderings, owner tables and relations (`p-content.json`, schema
    /// `rustred.p-content.v1`, beside `library.json`). `None` when the
    /// package has no such manifest (every package written before it) or the
    /// library was not loaded from a package directory. Unlike
    /// [`Self::identity`], which names versions and a revision label, two
    /// packages with different tables have different digests.
    pub fn content_digest(&self) -> Option<&PContentDigest> {
        self.content.get()
    }

    /// Batch 5 (Tier A): how to compute this library's content digest from
    /// its package's files (`blake3:<hex>`, the definition of `p-content.json`,
    /// version 1) when the package ships no `p-content.json`. The package
    /// loader sets it for a directory package without one; the first call
    /// wins. Nothing runs here: see [`Self::computed_content_digest`].
    pub fn set_content_computer(
        &self,
        computer: impl Fn() -> Result<String, String> + Send + Sync + 'static,
    ) {
        let _ = self.content_computer.set(Box::new(computer));
    }

    /// Batch 5 (Tier A): the content digest computed from the package's files
    /// by the computer the loader set ([`Self::set_content_computer`]), at
    /// the first call and once per process (later calls return the same
    /// result, a failure included). `None` when no computer was set: the
    /// package ships `p-content.json` ([`Self::content_digest`]) or the
    /// library was not loaded from a package directory. Only route (B) reads
    /// it (`batch_content`); it never enters [`Self::content_digest`], so
    /// whatever reads that (the sweep's row keeping, the terminal-row stores)
    /// behaves on a package without `p-content.json` exactly as before.
    pub fn computed_content_digest(&self) -> Option<Result<&str, &str>> {
        let computer = self.content_computer.get()?;
        Some(match self.computed_content.get_or_init(computer) {
            Ok(digest) => Ok(digest.as_str()),
            Err(error) => Err(error.as_str()),
        })
    }

    /// vk5l WP1: the original request of a typed refusal and its
    /// reproduction command line (`p5l_library reduce`).
    pub fn request_context(
        &self,
        inputs: &[(PresentationId, IntegralKey, Coefficient)],
    ) -> PRequestContext {
        self.request_context_of(inputs.iter().map(|(id, key, _)| (*id, key)))
    }

    /// [`Self::request_context`] of the keys of a request, in order.
    fn request_context_of<'k>(
        &self,
        keys: impl Iterator<Item = (PresentationId, &'k IntegralKey)>,
    ) -> PRequestContext {
        let inputs: Vec<PRequestInput> = keys
            .map(|(id, key)| PRequestInput {
                presentation: id,
                family: self
                    .presentations
                    .get(id.0 as usize)
                    .map_or_else(|| "?".to_owned(), |p| p.family.name().to_owned()),
                powers: key.powers().to_vec(),
            })
            .collect();
        let package = self.source.get().map_or("<package dir>", String::as_str);
        let keys: Vec<String> = inputs
            .iter()
            .map(|input| {
                let powers: Vec<String> = input.powers.iter().map(i64::to_string).collect();
                format!("p{}:{}", input.presentation.0, powers.join(","))
            })
            .collect();
        PRequestContext {
            library: self.identity(),
            reproduce: format!(
                "cargo run --release -p rustred-app --example p5l_library -- reduce '{package}' {}",
                keys.join(" ")
            ),
            inputs,
        }
    }

    /// vk5l WP2: a recipe failure with one rule chain from a request input
    /// to the failing key, searched inside the boxed owner (its rules and the
    /// recipe relations solved so far, no new solve, at most
    /// [`RECIPE_CHAIN_BUDGET`] keys): only from inputs that lie on that owner
    /// directly; otherwise the failure says why no chain is given.
    fn with_recipe_chain(&self, engine: &PEngine, error: PError) -> PError {
        let PError::RecipeFailed(mut failure) = error else {
            return error;
        };
        if failure.rule_chain.is_some() {
            return PError::RecipeFailed(failure);
        }
        let Some(request) = failure.request.clone() else {
            return PError::RecipeFailed(failure);
        };
        let mut direct = 0;
        for input in &request.inputs {
            let Some(class) = engine.direct_owner(input.presentation, &input.powers) else {
                continue;
            };
            let Some(owner) = self.owners.get(&class) else {
                continue;
            };
            let Ok(OwnerProgram::Lane(step)) = owner.program(self) else {
                continue;
            };
            if step
                .boxed_record()
                .is_none_or(|record| record.node != failure.node)
            {
                continue;
            }
            direct += 1;
            if let Some(chain) = step.recipe_chain(&input.powers, &failure.key, RECIPE_CHAIN_BUDGET)
            {
                failure.rule_chain = Some(chain);
                return PError::RecipeFailed(failure);
            }
        }
        failure.rule_chain_note = Some(if direct == 0 {
            format!(
                "not reconstructed: no request input lies directly on node {} (it is reached through routes \
                 from other sectors)",
                failure.node
            )
        } else {
            format!(
                "not found within {RECIPE_CHAIN_BUDGET} keys from the {direct} request input(s) on node {}",
                failure.node
            )
        });
        PError::RecipeFailed(failure)
    }

    /// vk5l WP1 (plan VK5L §3.4, decision Q7): the early check of a request
    /// against the box of a boxed node: an input on a sector a boxed Custom
    /// owner owns directly must lie in its box, else [`PError::OutsideBox`]
    /// naming node, key and the violated bound (before any step). Inputs on
    /// routed sectors are left to the dispatch check (the authoritative one).
    fn check_boxed_inputs(
        &self,
        engine: &PEngine,
        inputs: &[(PresentationId, IntegralKey, Coefficient)],
    ) -> Result<(), PError> {
        for (presentation, key, _) in inputs {
            let Some(class) = engine.direct_owner(*presentation, key.powers()) else {
                continue;
            };
            let Some(owner) = self.owners.get(&class) else {
                continue;
            };
            if owner.spec.lane != OwnerLane::Custom || self.open_nodes.contains_key(&class) {
                continue;
            }
            let Ok(OwnerProgram::Lane(step)) = owner.program(self) else {
                continue;
            };
            let Some(record) = step.boxed_record() else {
                continue;
            };
            // vk5l WP2 (user ruling 2026-11-14): under the Solve policy a key
            // outside the box is reduced at run time, not refused early.
            if super::recipes::outside_policy_of(&record.node)
                == super::recipes::POutsidePolicy::Solve
            {
                continue;
            }
            if let Some(violated) = record.violation(key.powers()) {
                return Err(PError::OutsideBox {
                    class,
                    key: key.clone(),
                    node: record.node.clone(),
                    definition: record.describe(),
                    violated: Some(Box::new(violated)),
                    request: None,
                });
            }
        }
        Ok(())
    }

    /// The owner of the sector of `key` (routes followed) when the library
    /// declares its node not closed.
    pub(super) fn open_owner(
        &self,
        presentation: PresentationId,
        key: &IntegralKey,
    ) -> Result<Option<(OwnerClassId, &POpenNode)>, PError> {
        let class = self
            .started_engine()?
            .sector_owner(self, presentation, key.powers())?;
        Ok(class.and_then(|class| self.open_nodes.get(&class).map(|node| (class, node))))
    }

    /// pbatch1 gate 2 (review N2): the arities of the library's Custom owners
    /// with a program that are not in `compiled` (for this build:
    /// [`crate::compiled_runtime_arities`]). A request reaching such an owner
    /// is refused for a property of the binary, not of the request.
    pub fn uncompiled_owner_arities(&self, compiled: &[usize]) -> BTreeSet<usize> {
        self.owners
            .values()
            .filter(|owner| owner.spec.payload.is_some())
            .map(|owner| {
                self.presentations
                    .get(owner.spec.presentation.0 as usize)
                    .map_or(0, |presentation| presentation.slots.len())
            })
            .filter(|arity| !compiled.contains(arity))
            .collect()
    }

    /// The refusal of a key whose owner (routes followed) has a program of an
    /// arity that is not compiled into this build.
    pub(super) fn uncompiled_owner(
        &self,
        presentation: PresentationId,
        key: &IntegralKey,
        compiled: &[usize],
    ) -> Result<Option<PError>, PError> {
        let class = self
            .started_engine()?
            .sector_owner(self, presentation, key.powers())?;
        let Some(owner) = class.and_then(|class| self.owners.get(&class)) else {
            return Ok(None);
        };
        let arity = self
            .presentations
            .get(owner.spec.presentation.0 as usize)
            .map_or(0, |presentation| presentation.slots.len());
        Ok(
            (owner.spec.payload.is_some() && !compiled.contains(&arity)).then(|| {
                PError::Unsupported(format!(
                    "custom owner arity {arity} is not compiled into this RustRed (registered: {compiled:?})"
                ))
            }),
        )
    }

    /// The refusal of [`Self::check_boxed_inputs`] for one of the keys.
    pub(super) fn boxed_refusal(
        &self,
        presentation: PresentationId,
        keys: &[IntegralKey],
    ) -> Result<Option<PError>, PError> {
        let inputs: Vec<_> = keys
            .iter()
            .map(|key| (presentation, key.clone(), self.context.one()))
            .collect();
        match self.check_boxed_inputs(self.started_engine()?, &inputs) {
            Ok(()) => Ok(None),
            Err(refusal @ PError::OutsideBox { .. }) => Ok(Some(refusal)),
            Err(error) => Err(error),
        }
    }

    /// The nonvanishing sectors of a presentation with the fewest lines.
    pub(super) fn smallest_sectors(
        &self,
        presentation: PresentationId,
    ) -> Result<Vec<u64>, PError> {
        self.started_engine()?.smallest_sectors(presentation)
    }

    /// The arities of the owner programs that reductions of keys with the lines
    /// `support` of a presentation (`None`: all its lines) can need
    /// ([`PEngine::needed_arities`]).
    pub(super) fn needed_arities(
        &self,
        presentation: PresentationId,
        support: Option<u64>,
    ) -> Result<Arc<BTreeSet<usize>>, PError> {
        let engine = self.started_engine()?;
        let support = match support {
            Some(support) => support,
            None => engine.lines(presentation)?,
        };
        engine.needed_arities(self, presentation, support)
    }

    pub(crate) fn started_engine(&self) -> Result<&PEngine, PError> {
        self.engine.get_or_init(|| PEngine::new(self))
    }

    /// Reduce one weighted sum of inputs of one loop count onto the terminals
    /// (`onto_masters = false`), or onto the masters in Forcer's G-scheme: the
    /// sum times `(eps G(1,1))^-L` with each terminal mapped through the
    /// library's [`PBasisMap`] (without one, `Unit` stays and a residual stays
    /// [`PBasis::Residual`]). Terms are sorted by basis and tag;
    /// [`PReduction::dimension`] is the loop count of the request. Every thread
    /// count and arithmetic returns the same terms and conditions.
    #[allow(clippy::mutable_key_type)] // PKey views cache their IntegralKey lazily; Hash/Ord read only the packed powers (rr-alloc)
    pub fn reduce(&self, mut request: PReductionRequest<'_>) -> Result<PReduction, PError> {
        let _call = super::chunking::PCallGuard::enter();
        // chunk1: a memory-bounded split when chunking is on (not for the
        // t-adic arithmetic, refused below, nor under a path census).
        super::chunking::clear_last_report();
        if let Some(chunking) = self.chunking_checked()?
            && !request.inputs.is_empty()
            && !matches!(request.arithmetic, OrderedWeightArithmetic::Tadic(..))
            && request
                .inspector
                .as_deref_mut()
                .and_then(PInspector::path_census)
                .is_none()
        {
            return self.reduce_chunked(request, chunking);
        }
        self.reduce_whole(request)
    }

    /// [`Self::reduce`] as one engine run (no chunking).
    #[allow(clippy::mutable_key_type)]
    fn reduce_whole(&self, request: PReductionRequest<'_>) -> Result<PReduction, PError> {
        // helper-vh2: the t-adic arithmetic has no exact terms (fail closed).
        if matches!(request.arithmetic, OrderedWeightArithmetic::Tadic(..)) {
            return Err(PError::Unsupported(
                "the t-adic arithmetic returns truncated series; call PLibrary::reduce_tadic"
                    .into(),
            ));
        }
        let (onto_masters, limits) = (request.onto_masters, request.limits);
        let run = self.run_request(request, false, None)?;
        let mut terms = PTermSum::default();
        let raw = run
            .output
            .terms
            .iter()
            .map(|(key, coefficient)| {
                let (terminal, tag) = run.engine.decode_terminal(key, self.terminal_limit())?;
                Ok((terminal, tag, coefficient.clone()))
            })
            .collect::<Result<Vec<_>, PError>>()?;
        let raw = self.expand_extra_terminals(raw, &limits)?;
        if onto_masters {
            self.onto_masters(run.loops, raw, &limits, &mut terms)?;
        } else {
            for (terminal, tag, coefficient) in raw {
                terms.add(self, Self::plain_basis(terminal), tag, coefficient, &limits)?;
            }
        }
        Ok(PReduction {
            dimension: i64::from(run.loops),
            terms: terms.into_terms(),
            nonzero_conditions: run.output.nonzero_conditions,
            statistics: PStatistics {
                work: run.output.work,
                progress: run.output.progress,
            },
            outside_certified: run.outside.into_iter().collect(),
            relation_cache: super::relation_entries::relation_cache_statistics()
                .since(&run.cache_before),
        })
    }

    /// The engine run of one request (the body of [`Self::reduce`] before
    /// its terminals are mapped). `tadic`: the run accepts the t-adic
    /// arithmetic, and its terminal targets are raised by the poles of the
    /// basis rows when the request maps onto the masters.
    #[allow(clippy::mutable_key_type)] // PKey views cache their IntegralKey lazily; Hash/Ord read only the packed powers (rr-alloc)
    fn run_request(
        &self,
        request: PReductionRequest<'_>,
        tadic: bool,
        variants: Option<&PTadicVariants>,
    ) -> Result<PRun<'_>, PError> {
        // chunk1 (CH-4): an engine run is a RustRed call in progress.
        let _call = super::chunking::PCallGuard::enter();
        let PReductionRequest {
            inputs,
            arithmetic,
            scheduler,
            step_cache,
            uncovered,
            onto_masters,
            limits,
            inspector,
        } = request;
        let retain = uncovered == PUncoveredPolicy::Retain;
        // vk5l WP1: a retained terminal's id is local to this process.
        let step_cache = if retain { None } else { step_cache };
        let loops = self.request_loops(&inputs)?;
        // vk5l WP1: the original request, recorded on a typed refusal.
        let context = Arc::new(self.request_context(&inputs));
        let with_request = |error: PError| error.with_request(&context);
        if let Some(cache) = &step_cache {
            let binding = self.step_cache_binding()?;
            cache.check_binding(
                binding.adapter,
                &binding.family_fingerprint,
                &self.context,
                binding.unresolved_policy,
            )?;
        }
        let engine = self.engine.get_or_init(|| PEngine::new(self))?;
        if !retain {
            self.check_boxed_inputs(engine, &inputs)
                .map_err(with_request)?;
        }
        // helper-vh2 B3: weight vectors: record with distinct random marker
        // weights, then hand the per-key weight of every vector to the replay
        // (keyed by the key's marker sum: inputs merged into one key add up).
        let mut markers: Vec<u64> = Vec::new();
        let mut init_weights = Vec::new();
        let initial = match variants.filter(|v| !v.weight_vectors.is_empty()) {
            None => engine.initial(self, inputs, &limits)?,
            Some(variants) => {
                use rand::{Rng, SeedableRng};
                if variants
                    .weight_vectors
                    .iter()
                    .any(|vector| vector.len() != inputs.len())
                {
                    return Err(PError::Unsupported(
                        "a t-adic weight vector has not one weight per input".into(),
                    ));
                }
                let mut rng = rand::rngs::StdRng::seed_from_u64(TADIC_MARKER_SEED);
                let mut used = BTreeSet::new();
                while markers.len() < inputs.len() {
                    let marker = rng.random_range((1u64 << 40)..(1u64 << 56));
                    if used.insert(marker) {
                        markers.push(marker);
                    }
                }
                let with =
                    |weights: Vec<Coefficient>| -> Vec<(PresentationId, IntegralKey, Coefficient)> {
                        inputs
                            .iter()
                            .zip(weights)
                            .map(|((presentation, key, _), weight)| {
                                (*presentation, key.clone(), weight)
                            })
                            .collect()
                    };
                let recorded = engine.initial(
                    self,
                    with(
                        markers
                            .iter()
                            .map(|&m| self.context.unsigned_integer(u128::from(m)))
                            .collect(),
                    ),
                    &limits,
                )?;
                let mut per_vector = Vec::with_capacity(variants.weight_vectors.len());
                for vector in &variants.weight_vectors {
                    if vector.iter().any(|w| constant_rational(w).is_none()) {
                        return Err(PError::Unsupported(
                            "t-adic weights must be constant in d".into(),
                        ));
                    }
                    per_vector.push(engine.initial(self, with(vector.clone()), &limits)?);
                }
                for (key, marker) in &recorded {
                    let marker = constant_integer(marker).ok_or_else(|| {
                        PError::Unsupported("a merged t-adic marker is not an integer".into())
                    })?;
                    let mut row = Vec::with_capacity(per_vector.len());
                    for initial in &per_vector {
                        row.push(match initial.get(key) {
                            Some(weight) => constant_rational(weight).ok_or_else(|| {
                                PError::Unsupported("t-adic weights must be constant in d".into())
                            })?,
                            None => (
                                symbolica::domains::integer::Integer::zero(),
                                symbolica::domains::integer::Integer::one(),
                            ),
                        });
                    }
                    init_weights.push((marker, row));
                }
                if per_vector
                    .iter()
                    .any(|initial| initial.keys().any(|key| !recorded.contains_key(key)))
                {
                    return Err(PError::Unsupported(
                        "a t-adic weight vector reaches a key the recording did not admit".into(),
                    ));
                }
                recorded
            }
        };
        let tadic_variants = variants.map(|variants| TadicVariants {
            seeds: variants.seeds.clone(),
            init_weights,
        });
        let cache_before = super::relation_entries::relation_cache_statistics();
        let mut outside = BTreeSet::new();
        let output = engine
            .run_reporting(
                self,
                initial,
                arithmetic,
                scheduler,
                step_cache.as_deref(),
                limits,
                inspector,
                retain,
                &mut outside,
                tadic.then_some(onto_masters.then_some(loops)),
                tadic_variants,
            )
            .map_err(with_request)
            .map_err(|error| self.with_recipe_chain(engine, error))?;
        Ok(PRun {
            loops,
            engine,
            output,
            outside,
            cache_before,
            markers,
        })
    }

    /// helper-vh2: reduce one weighted sum of inputs with the t-adic
    /// arithmetic ([`OrderedWeightArithmetic::Tadic`]): the terms of
    /// [`Self::reduce`] (same bases, tags and `onto_masters` convention), each
    /// as its Laurent series at `d0` modulo every replayed prime, through at
    /// least the absolute precision `order`. Weights must be constant in `d`
    /// for the series of a weighted sum to be the weighted sum of the series
    /// (any exact weights are allowed: they are part of the trace).
    #[allow(clippy::mutable_key_type)] // PKey views cache their IntegralKey lazily; Hash/Ord read only the packed powers (rr-alloc)
    pub fn reduce_tadic(&self, request: PReductionRequest<'_>) -> Result<PTadicReduction, PError> {
        self.reduce_tadic_variants(request, &PTadicVariants::default())
    }

    /// helper-vh2 B3: [`Self::reduce_tadic`] with ONE recording replayed for
    /// every seed and every weight vector of `variants` (images labelled by
    /// seed and vector). Each replay certifies the recorded erasures at its
    /// own check points with its own weights.
    #[allow(clippy::mutable_key_type)] // PKey views cache their IntegralKey lazily; Hash/Ord read only the packed powers (rr-alloc)
    pub fn reduce_tadic_variants(
        &self,
        request: PReductionRequest<'_>,
        variants: &PTadicVariants,
    ) -> Result<PTadicReduction, PError> {
        let OrderedWeightArithmetic::Tadic(_, options) = request.arithmetic else {
            return Err(PError::Unsupported(
                "reduce_tadic needs the tadic arithmetic".into(),
            ));
        };
        let onto_masters = request.onto_masters;
        let run = self.run_request(request, true, Some(variants))?;
        let engine_error = |detail: &str| {
            PError::Engine(ReductionError::ModularWeights {
                detail: detail.to_owned(),
            })
        };
        let tadic = run
            .output
            .tadic
            .as_ref()
            .ok_or_else(|| engine_error("a t-adic request returned no series"))?;
        // Per live terminal: its outputs (basis, tag, exact multiplier).
        let mut rows = Vec::with_capacity(tadic.terminals.len());
        for key in &tadic.terminals {
            let (terminal, tag) = run.engine.decode_terminal(key, self.terminal_limit())?;
            self.refuse_extra_terminal_tadic(terminal)?;
            rows.push(if onto_masters {
                self.tadic_rows(run.loops, terminal, &tag)?
            } else {
                vec![(Self::plain_basis(terminal), tag, None)]
            });
        }
        let mut images = Vec::with_capacity(tadic.images.len());
        for image in &tadic.images {
            let mut sums: BTreeMap<(PBasisOrder, GammaTag), TadicSeries> = BTreeMap::new();
            for (entries, series) in rows.iter().zip(&image.terminals) {
                for (basis, tag, multiplier) in entries {
                    let value = match multiplier {
                        None => series.clone(),
                        Some(multiplier) => {
                            scale_series(series, multiplier, options.d0, image.prime)
                                .map_err(PError::Engine)?
                                .ok_or_else(|| {
                                    engine_error(
                                        "a t-adic prime divides the leading Taylor coefficient \
                                         of a basis-row denominator; rerun with another seed",
                                    )
                                })?
                        }
                    };
                    match sums.entry((PBasisOrder::of(basis.clone()), tag.clone())) {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(value);
                        }
                        std::collections::btree_map::Entry::Occupied(mut entry) => {
                            let sum = add_series(entry.get(), &value, image.prime);
                            entry.insert(sum);
                        }
                    }
                }
            }
            images.push(PTadicImage {
                prime: image.prime,
                seed: image.seed,
                vector: image.vector,
                terms: sums
                    .into_iter()
                    .map(|((basis, tag), series)| PTadicTerm {
                        basis: basis.into_basis(),
                        tag,
                        series,
                    })
                    .collect(),
            });
        }
        Ok(PTadicReduction {
            dimension: i64::from(run.loops),
            d0: options.d0,
            order: options.order,
            images,
            nonzero_conditions: run.output.nonzero_conditions,
            statistics: PStatistics {
                work: run.output.work,
                progress: run.output.progress,
            },
            outside_certified: run.outside.into_iter().collect(),
            relation_cache: super::relation_entries::relation_cache_statistics()
                .since(&run.cache_before),
            recording_markers: run.markers,
        })
    }

    /// helper-vh2: the outputs of one terminal under [`Self::onto_masters`]:
    /// `(basis, tag, exact multiplier)`, the multiplier being `(d-3)^L`
    /// times the basis-row coefficient (the same convention as
    /// `onto_masters`, which multiplies the exact coefficient by both).
    /// TODO(helper-vh2): share this with `onto_masters` once the exact path
    /// may be touched (kept separate so that the gated exact path is
    /// byte-for-byte unchanged).
    fn tadic_rows(
        &self,
        loops: u8,
        terminal: PTerminalId,
        tag: &GammaTag,
    ) -> Result<Vec<(PBasis, GammaTag, Option<Coefficient>)>, PError> {
        let context = &self.context;
        // TODO(helper-vh2): `onto_masters` uses the request's limits; the
        // t-adic rows use the defaults (the request is consumed by the run).
        let exact = ReductionLimits::default().exact_algebra;
        let algebra = |error| PError::Engine(ReductionError::ExactAlgebra(error));
        let l = i16::from(loops);
        let scheme = GammaTag::from_pairs([(1, -l), (-1, -2 * l), (-2, l)])?;
        let d = context.parameter("d").ok_or(PError::ContextMismatch)?;
        let d_minus_3 = context
            .try_sub(&d, &context.integer(3), exact)
            .map_err(algebra)?;
        let mut factor = context.one();
        for _ in 0..loops {
            factor = context
                .try_mul(&factor, &d_minus_3, exact)
                .map_err(algebra)?;
        }
        let tag = tag.add(&scheme);
        tag.encode_dense(&mut Vec::new())?;
        let Some(map) = self
            .basis_map
            .as_ref()
            .filter(|_| (terminal.0 as usize) < self.terminals.len())
        else {
            return Ok(vec![(Self::plain_basis(terminal), tag, Some(factor))]);
        };
        let row = map.map(terminal, &tag)?;
        if row.is_empty() {
            return Err(PError::MalformedLibrary(format!(
                "the basis map has no row for terminal {}",
                terminal.0
            )));
        }
        let mut entries = Vec::with_capacity(row.len());
        for term in row {
            if !context.contains(&term.coefficient) {
                return Err(PError::ContextMismatch);
            }
            term.tag.encode_dense(&mut Vec::new())?;
            let multiplier = context
                .try_mul(&factor, &term.coefficient, exact)
                .map_err(algebra)?;
            entries.push((term.basis, term.tag, Some(multiplier)));
        }
        Ok(entries)
    }

    /// helper-vh2: the smallest valuation at `d0` (over Q) of the exact
    /// multipliers of one terminal's outputs (`0` when it has none that is
    /// nonzero): its t-adic target is `order` minus this.
    pub(crate) fn tadic_row_valuation(
        &self,
        loops: Option<u8>,
        terminal: PTerminalId,
        tag: &GammaTag,
        d0: i64,
    ) -> Result<i32, PError> {
        self.refuse_extra_terminal_tadic(terminal)?;
        let Some(loops) = loops else {
            return Ok(0);
        };
        let mut lowest: Option<i32> = None;
        for (_, _, multiplier) in self.tadic_rows(loops, terminal, tag)? {
            let Some(multiplier) = multiplier else {
                continue;
            };
            if let Some(valuation) =
                coefficient_valuation(&multiplier, d0).map_err(PError::Engine)?
            {
                lowest = Some(lowest.map_or(valuation, |lowest| lowest.min(valuation)));
            }
        }
        Ok(lowest.unwrap_or(0))
    }

    /// vk5l-physrun channel replay: reduce several input sums ("channels") of
    /// one loop count with the same options, recording the forward pass ONCE
    /// over a random integer combination of the channels and replaying the
    /// (input-linear) trace per channel with that channel's own inputs. Every
    /// zero decision of the mixed recording is re-checked per channel by the
    /// replay (`Cancel` checks at every point); on any failure the channels
    /// are reduced one by one with [`Self::reduce`]. Only modular arithmetics;
    /// otherwise, and with `RUSTRED_P_CHANNEL_REPLAY=off`, one by one.
    #[allow(clippy::mutable_key_type)]
    pub fn reduce_channels(
        &self,
        channels: Vec<Vec<(PresentationId, IntegralKey, Coefficient)>>,
        template: PReductionRequest<'_>,
    ) -> Result<Vec<PReduction>, PError> {
        self.reduce_channels_with(channels, template, false)
    }

    /// opcount1 grouped rows: [`Self::reduce_channels`] whose every result is
    /// that of a reduction of its channel alone: its terms, and its OWN
    /// nonzero conditions (the guards of the steps that reduction makes, in
    /// its order; [`Self::reduce_channels`] gives every channel the guards of
    /// the mixed walk), with terminals whose value is zero for the channel
    /// left out. A request that meets keys outside a certified set, or whose
    /// per-channel guards cannot be derived, falls back to one reduction per
    /// channel, as any failure of the channel replay does.
    #[allow(clippy::mutable_key_type)]
    pub fn reduce_channels_per_input(
        &self,
        channels: Vec<Vec<(PresentationId, IntegralKey, Coefficient)>>,
        template: PReductionRequest<'_>,
    ) -> Result<Vec<PReduction>, PError> {
        self.reduce_channels_with(channels, template, true)
    }

    /// pbatch1 R1: ONE joint run of the channel replay, typed, WITHOUT the
    /// one-by-one retry of [`Self::reduce_channels`] /
    /// [`Self::reduce_channels_per_input`] (and without their `eprintln`): the
    /// caller decides what follows a decline. `per_input` chooses the guards:
    /// each channel's OWN nonzero conditions in its single run's order (as
    /// [`Self::reduce_channels_per_input`]) or the joint ones (as
    /// [`Self::reduce_channels`]).
    ///
    /// - [`PChannelOutcome::Replayed`]: result `j` is that of `channels[j]`
    ///   alone (its terms; with `per_input` also its conditions, in order),
    ///   with its echo: the position `j` and [`p_inputs_digest`] of
    ///   `channels[j]`, computed where the channel's input map is built and
    ///   carried with its terms through the replay (a mismatch is an error).
    ///   Work counters, outside keys and relation-cache figures are the joint
    ///   run's, copied into every result (as the existing entries do); the
    ///   walk and guard-pass seconds, and per channel the replay seconds,
    ///   points, operations and primes, are reported beside.
    /// - [`PChannelOutcome::Declined`]: the joint route cannot give this
    ///   call's results, a reduction of each channel alone can (or meets that
    ///   channel's own error): exactly the five reasons of [`PChannelDecline`].
    ///   Nothing of the call is kept: no partial result, no state on the
    ///   thread.
    /// - `Err`: every other failure (engine and resource errors, refusals met
    ///   in the walk, `MalformedLibrary`, internal errors); nothing is kept.
    ///
    /// Refused before any work (`Err(PError::Unsupported)`): fewer than two
    /// channels; an arithmetic other than `ModularSampled` /
    /// `ModularPolynomial` (exact or t-adic); a template with inputs or an
    /// inspector. It does not read `RUSTRED_P_CHANNEL_REPLAY`. The template's
    /// step cache is not used: the joint walk takes none. The channels are
    /// moved into the engine one by one: no copy of the caller's inputs and no
    /// union of them is kept; the error context (every channel's keys, for a
    /// typed refusal) is built before they move.
    ///
    /// chunk1: with chunking on ([`Self::set_chunking`]) the call is split
    /// into memory-bounded chunks ([`Self::try_reduce_channels_chunked`]).
    #[allow(clippy::mutable_key_type)]
    pub fn try_reduce_channels(
        &self,
        channels: Vec<Vec<(PresentationId, IntegralKey, Coefficient)>>,
        template: PReductionRequest<'_>,
        per_input: bool,
    ) -> Result<PChannelOutcome, PError> {
        // CH-8: a refusal of the environment leaves no earlier report behind.
        super::chunking::clear_last_report();
        self.try_reduce_channels_with(channels, template, per_input, self.chunking_checked()?)
    }

    /// chunk1: [`Self::try_reduce_channels`] split into memory-bounded chunks
    /// with the given setting, whatever [`Self::set_chunking`] says (the same
    /// refusals first): one plan over the union of the channels' keys; per
    /// chunk ONE joint run over the channels restricted to its keys (a chunk
    /// holding keys of one channel only reduces that channel alone); per
    /// channel the chunk results are added exactly. A decline met in any
    /// chunk declines the call (channel positions are the call's); a key that
    /// alone exceeds the bound fails it ([`PError::ChunkOverBound`]); nothing
    /// is kept. A channel whose result is a sum of several chunks is listed in
    /// [`super::chunking::PChunkReport::split`] ([`super::chunking::last_report`]):
    /// its conditions (per input) are the union of its chunks' (a superset of
    /// its own, ordered by [`PChunking::guards`]); every other channel's
    /// result is that of the unsplit call. Echoes: each channel's position and
    /// [`p_inputs_digest`] of its inputs as given. Figures: walk, guard and
    /// replay seconds, points, operations and primes summed over the chunks;
    /// `union_keys` the sum of the chunks'.
    #[allow(clippy::mutable_key_type)]
    pub fn try_reduce_channels_chunked(
        &self,
        channels: Vec<Vec<(PresentationId, IntegralKey, Coefficient)>>,
        template: PReductionRequest<'_>,
        per_input: bool,
        chunking: PChunking,
    ) -> Result<PChannelOutcome, PError> {
        self.try_reduce_channels_with(channels, template, per_input, Some(chunking))
    }

    #[allow(clippy::mutable_key_type)]
    fn try_reduce_channels_with(
        &self,
        channels: Vec<Vec<(PresentationId, IntegralKey, Coefficient)>>,
        template: PReductionRequest<'_>,
        per_input: bool,
        chunking: Option<PChunking>,
    ) -> Result<PChannelOutcome, PError> {
        let _call = super::chunking::PCallGuard::enter();
        super::chunking::clear_last_report();
        let PReductionRequest {
            inputs,
            arithmetic,
            scheduler,
            step_cache: _,
            uncovered,
            onto_masters,
            limits,
            inspector,
        } = template;
        let refuse = |why: &str| Err(PError::Unsupported(format!("try_reduce_channels: {why}")));
        if !matches!(
            arithmetic,
            OrderedWeightArithmetic::ModularSampled(..)
                | OrderedWeightArithmetic::ModularPolynomial(..)
        ) {
            return refuse("the channel replay needs ModularSampled or ModularPolynomial");
        }
        if channels.len() < 2 {
            return refuse("fewer than two channels (reduce one channel with PLibrary::reduce)");
        }
        if !inputs.is_empty() {
            return refuse("the template has inputs (the channels are the inputs)");
        }
        if inspector.is_some() {
            return refuse("a channel call takes no inspector");
        }
        // chunk1: under chunking, one joint run per memory-bounded chunk.
        if let Some(chunking) = chunking {
            return self.try_reduce_channels_split(
                channels,
                arithmetic,
                scheduler,
                uncovered,
                onto_masters,
                limits,
                per_input,
                chunking,
            );
        }
        match self.reduce_channels_joint(
            channels,
            arithmetic,
            scheduler,
            uncovered,
            onto_masters,
            limits,
            per_input,
            true,
        ) {
            Ok(replay) => Ok(PChannelOutcome::Replayed(replay)),
            Err(PJointFailure {
                decline: Some(reason),
                ..
            }) => Ok(PChannelOutcome::Declined { reason }),
            Err(PJointFailure { error, .. }) => Err(error),
        }
    }

    #[allow(clippy::mutable_key_type)]
    fn reduce_channels_with(
        &self,
        channels: Vec<Vec<(PresentationId, IntegralKey, Coefficient)>>,
        template: PReductionRequest<'_>,
        per_input: bool,
    ) -> Result<Vec<PReduction>, PError> {
        let _call = super::chunking::PCallGuard::enter();
        // chunk1: one plan over the union of the channels' keys.
        super::chunking::clear_last_report();
        let chunking = self.chunking_checked()?;
        if channels.len() >= 2
            && let Some(chunking) = chunking
            && !matches!(template.arithmetic, OrderedWeightArithmetic::Tadic(..))
        {
            return self.reduce_channels_chunked(channels, template, per_input, chunking);
        }
        self.reduce_channels_plain(channels, template, per_input, false)
    }

    /// [`Self::reduce_channels_with`] without chunking; `inner`: a chunk of a
    /// chunked call (its one-by-one reductions are not chunked again, and a
    /// stop by the chunk's memory bound is not followed by the fallback).
    #[allow(clippy::mutable_key_type)]
    fn reduce_channels_plain(
        &self,
        channels: Vec<Vec<(PresentationId, IntegralKey, Coefficient)>>,
        template: PReductionRequest<'_>,
        per_input: bool,
        inner: bool,
    ) -> Result<Vec<PReduction>, PError> {
        let PReductionRequest {
            arithmetic,
            scheduler,
            step_cache,
            uncovered,
            onto_masters,
            limits,
            ..
        } = template;
        let one_by_one = |channels: Vec<Vec<(PresentationId, IntegralKey, Coefficient)>>| {
            channels
                .into_iter()
                .map(|inputs| {
                    let reduce = if inner {
                        Self::reduce_whole
                    } else {
                        Self::reduce
                    };
                    reduce(self, PReductionRequest {
                        inputs,
                        arithmetic,
                        scheduler,
                        step_cache: step_cache.clone(),
                        uncovered,
                        onto_masters,
                        limits,
                        inspector: None,
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        };
        let enabled = !matches!(
            std::env::var("RUSTRED_P_CHANNEL_REPLAY").as_deref(),
            Ok("0" | "off" | "false")
        );
        if !enabled || channels.len() < 2 || arithmetic == OrderedWeightArithmetic::Exact {
            return one_by_one(channels);
        }
        // pbatch1 R1: the joint run (the core of `try_reduce_channels`) takes
        // a copy: these entries keep the channels for their one-by-one retry.
        match self.reduce_channels_joint(
            channels.clone(),
            arithmetic,
            scheduler,
            uncovered,
            onto_masters,
            limits,
            per_input,
            false,
        ) {
            Ok(replay) => Ok(replay
                .results
                .into_iter()
                .map(|result| result.reduction)
                .collect()),
            // chunk1: a chunk stopped by its memory bound is halved by the
            // caller, not reduced channel by channel.
            Err(PJointFailure { error, .. }) if inner && super::chunking::armed_tripped() => {
                Err(error)
            }
            Err(PJointFailure { error, .. }) => {
                eprintln!(
                    "rustred channel replay: falling back to one reduction per channel ({error})"
                );
                one_by_one(channels)
            }
        }
    }

    /// The joint run of the channel replay, shared by the entries above: one
    /// recording over the mix, one replay per channel. `echo`: digest each
    /// channel's inputs ([`p_inputs_digest`]) and check that result `j` comes
    /// back with channel `j`'s digest (otherwise the echoes are zeros and
    /// unchecked). Takes the channels by value: each is moved into the engine;
    /// no union of them is collected. A failure says which decline it is, if
    /// any. Its checks, in order, and its errors are those of the joint run
    /// before pbatch1 R1.
    #[allow(clippy::mutable_key_type, clippy::too_many_arguments)]
    fn reduce_channels_joint(
        &self,
        channels: Vec<Vec<(PresentationId, IntegralKey, Coefficient)>>,
        arithmetic: OrderedWeightArithmetic,
        scheduler: OrderedSchedulerOptions,
        uncovered: PUncoveredPolicy,
        onto_masters: bool,
        limits: ReductionLimits,
        per_input: bool,
        echo: bool,
    ) -> Result<PChannelReplay, PJointFailure> {
        let retain = uncovered == PUncoveredPolicy::Retain;
        let loops = self.loops_of(channels.iter().flatten().map(|(id, ..)| *id))?;
        // vk5l WP1: the original request (every channel's keys, in order),
        // recorded on a typed refusal; built before the inputs move.
        let context = Arc::new(
            self.request_context_of(channels.iter().flatten().map(|(id, key, _)| (*id, key))),
        );
        let with_request = |error: PError| error.with_request(&context);
        let engine = self.engine.get_or_init(|| PEngine::new(self))?;
        if !retain {
            // The first refusal of the channels' inputs in order.
            for inputs in &channels {
                self.check_boxed_inputs(engine, inputs)
                    .map_err(with_request)?;
            }
        }
        // The mix only decides the recording's zero tests (probe values,
        // formed by the recorder from the channels and these weights); the
        // admitted values are placeholders, replaced per channel at replay.
        let count = channels.len();
        let mut initials = Vec::with_capacity(count);
        let mut lambdas = Vec::with_capacity(count);
        let mut echoes = Vec::with_capacity(count);
        let mut mixed = BTreeMap::<super::engine::PKey, Coefficient>::new();
        let one = self.context.one();
        // A fixed LCG: random-looking, reproducible integer weights.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for inputs in channels {
            echoes.push(if echo {
                p_inputs_digest(&inputs).0
            } else {
                [0u8; 32]
            });
            let initial = engine.initial(self, inputs, &limits)?;
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            lambdas.push((state >> 33) % 1_000_003 + 1);
            for (key, value) in &initial {
                if !value.is_zero() {
                    mixed.entry(key.clone()).or_insert_with(|| one.clone());
                }
            }
            initials.push(initial);
        }
        let union_keys = mixed.len();
        let expected = echoes.clone();
        crate::reduction::ordered_reduction::modular_channels_set(initials, lambdas, echoes);
        crate::reduction::ordered_reduction::modular_channels_set_per_input(per_input);
        let cache_before = super::relation_entries::relation_cache_statistics();
        let mut outside = BTreeSet::new();
        let run = engine.run_reporting(
            self,
            mixed,
            arithmetic,
            scheduler,
            None,
            limits,
            None,
            retain,
            &mut outside,
            // channel replay is not a t-adic request
            None,
            None,
        );
        // Everything the run left on this thread is taken, whatever its end.
        let declined = crate::reduction::ordered_reduction::modular_channels_take_declined();
        let (walk_seconds, guard_seconds) =
            crate::reduction::ordered_reduction::modular_channels_take_seconds();
        let per_channel_conditions =
            crate::reduction::ordered_reduction::modular_channels_take_out_conditions();
        let per_channel = crate::reduction::ordered_reduction::modular_channels_take_out();
        let output = run.map_err(|error| PJointFailure {
            error: with_request(error),
            decline: declined
                .map(|(decline, channel)| PChannelDecline::from_modular(decline, channel)),
        })?;
        let per_channel = per_channel.ok_or_else(|| {
            PError::MalformedLibrary("channel replay left no per-channel output".to_owned())
        })?;
        if per_channel.len() != count {
            return Err(
                PError::MalformedLibrary("channel replay: wrong channel count".to_owned()).into(),
            );
        }
        let relation_cache =
            super::relation_entries::relation_cache_statistics().since(&cache_before);
        let outside: Vec<_> = outside.into_iter().collect();
        // opcount1 grouped rows: each channel's own conditions; keys outside a
        // certified set cannot be told apart per channel here, so such a
        // request is declined (each channel alone names its own).
        let mut own_conditions = match (per_input, per_channel_conditions) {
            (false, _) => None,
            (true, Some(lists)) if lists.len() == per_channel.len() => {
                if !outside.is_empty() {
                    return Err(PJointFailure {
                        error: PError::Unsupported(
                            "per-input channel replay: keys outside a certified set were met"
                                .to_owned(),
                        ),
                        decline: Some(PChannelDecline::OutsideCertified { keys: outside }),
                    });
                }
                Some(lists.into_iter())
            }
            (true, _) => {
                return Err(PError::MalformedLibrary(
                    "per-input channel replay: no per-channel conditions".to_owned(),
                )
                .into());
            }
        };
        let mut results = Vec::with_capacity(per_channel.len());
        for (index, (channel, expected)) in per_channel.into_iter().zip(expected).enumerate() {
            if echo && channel.echo != expected {
                return Err(PError::MalformedLibrary(format!(
                    "channel replay: result {index} carries the echo of another channel"
                ))
                .into());
            }
            let mut terms = PTermSum::default();
            let raw = channel
                .terms
                .iter()
                // A terminal zero for this channel (live only through other
                // channels' inputs) is not a term of its own reduction.
                .filter(|(_, coefficient)| !(per_input && coefficient.is_zero()))
                .map(|(key, coefficient)| {
                    let (terminal, tag) = engine.decode_terminal(key, self.terminal_limit())?;
                    Ok((terminal, tag, coefficient.clone()))
                })
                .collect::<Result<Vec<_>, PError>>()?;
            let raw = self.expand_extra_terminals(raw, &limits)?;
            if onto_masters {
                self.onto_masters(loops, raw, &limits, &mut terms)?;
            } else {
                for (terminal, tag, coefficient) in raw {
                    terms.add(self, Self::plain_basis(terminal), tag, coefficient, &limits)?;
                }
            }
            let nonzero_conditions = match own_conditions.as_mut() {
                Some(lists) => lists.next().ok_or_else(|| {
                    PError::MalformedLibrary(
                        "per-input channel replay: a channel without conditions".to_owned(),
                    )
                })?,
                None => output.nonzero_conditions.clone(),
            };
            results.push(PChannelResult {
                channel: index,
                inputs_digest: PInputsDigest(channel.echo),
                reduction: PReduction {
                    dimension: i64::from(loops),
                    terms: terms.into_terms(),
                    nonzero_conditions,
                    statistics: PStatistics {
                        work: output.work,
                        progress: output.progress,
                    },
                    outside_certified: outside.clone(),
                    relation_cache,
                },
                replay_seconds: channel.replay_seconds,
                points: channel.points,
                ops: channel.ops,
                primes: channel.primes,
            });
        }
        Ok(PChannelReplay {
            results,
            union_keys,
            walk_seconds,
            guard_seconds,
        })
    }

    /// chunk1: the first plan of a chunked call over `inputs`
    /// ([`super::chunking::plan`]): groups = owner classes of the sectors.
    fn chunk_plan(
        &self,
        inputs: &[(PresentationId, IntegralKey, Coefficient)],
        max_keys: usize,
        max_weight: f64,
    ) -> Result<Vec<Chunk>, PError> {
        let engine = self.started_engine()?;
        let mut keys = Vec::with_capacity(inputs.len());
        for (index, (presentation, key, _)) in inputs.iter().enumerate() {
            let group = engine
                .sector_owner(self, *presentation, key.powers())?
                .map_or(u64::MAX, |class| class.0);
            keys.push(PlanKey::new(index, group, *presentation, key));
        }
        let groups: BTreeSet<u64> = keys.iter().map(|key| key.group).collect();
        let covers = self.chunk_covers(&groups);
        Ok(super::chunking::plan(keys, max_keys, max_weight, &covers))
    }

    /// chunk1: for every plan group (owner class) with a library node, the
    /// other groups whose nodes lie below it in the library DAG (its walk
    /// reaches their sectors). Empty without a topology.
    fn chunk_covers(&self, groups: &BTreeSet<u64>) -> BTreeMap<u64, BTreeSet<u64>> {
        let Some(dag) = self.topology.as_ref() else {
            return BTreeMap::new();
        };
        let position: std::collections::HashMap<u32, usize> = dag
            .nodes
            .iter()
            .enumerate()
            .map(|(at, node)| (node.index, at))
            .collect();
        let node_of = |group: u64| {
            self.census
                .classes()
                .get(&OwnerClassId(group))
                .and_then(|class| class.node)
                .map(|node| node.0)
        };
        let mut by_node: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
        for &group in groups {
            if let Some(node) = node_of(group) {
                by_node.entry(node).or_default().push(group);
            }
        }
        let mut covers = BTreeMap::new();
        for &group in groups {
            let Some(start) = node_of(group) else {
                continue;
            };
            let mut seen = std::collections::HashSet::from([start]);
            let mut stack = vec![start];
            let mut below = BTreeSet::new();
            while let Some(node) = stack.pop() {
                let Some(&at) = position.get(&node) else {
                    continue;
                };
                for &child in &dag.nodes[at].children {
                    if seen.insert(child) {
                        stack.push(child);
                        if let Some(members) = by_node.get(&child) {
                            below.extend(members.iter().copied().filter(|&other| other != group));
                        }
                    }
                }
            }
            if !below.is_empty() {
                covers.insert(group, below);
            }
        }
        covers
    }

    /// chunk1: the library node of a plan group, for the report.
    fn chunk_group_name(&self, group: u64) -> String {
        if group == u64::MAX {
            return "none".to_owned();
        }
        match self
            .census
            .classes()
            .get(&OwnerClassId(group))
            .and_then(|class| class.node)
        {
            Some(node) => format!("N{}", node.0),
            None => format!("class:{group:016x}"),
        }
    }

    /// chunk1: what a chunked call keeps between its chunks and can drop
    /// without changing a value: decoded owner programs (rebuilt on use), the
    /// program budget's unheld payloads, and the process caches of zero
    /// certificates, prepared insertion weights, canonical forms and orders.
    /// Returns the bytes the programs report freed.
    pub fn release_kept(&self) -> u64 {
        let mut bytes = 0u64;
        for owner in self.owners.values() {
            if let Some(OwnerProgram::Lane(step)) = owner.loaded_program() {
                bytes += step.release_program();
            }
        }
        if let Some(budget) = &self.program_budget {
            bytes += budget.release_unheld();
        }
        super::custom::release_zero_certificate_cache();
        super::insertion::release_prepared();
        super::step_memo::release_thread_pools();
        super::engine::canon_cache::release();
        super::engine::order_cache::release();
        super::engine::light::clear();
        bytes
    }

    /// chunk1: run the chunks of a plan one after the other, each under the
    /// memory bound; `run` reduces one chunk, `absorb` adds its result. With
    /// [`PChunking::isolate`] (default on Linux) a chunk runs in a
    /// forked child process ([`super::chunking::run_forked`]) and its result
    /// comes back encoded (`encode` / `decode`): every chunk starts from this
    /// process's memory and returns all of its own at exit (measured: in one
    /// process a stopped chunk left most of its peak resident, pinned by
    /// caches made during its walk). A child that fails otherwise than by the
    /// bound is reproduced here, so that the typed error is returned; a child
    /// killed by SIGKILL (the kernel's memory killer) counts as stopped; one
    /// that ends otherwise without a result (e.g. stopped by the stall
    /// watchdog, `RUSTRED_P_CHUNK_STALL_SECONDS`) is run here instead.
    /// Without isolation the chunk runs here ([`super::chunking::run_armed`]).
    /// A chunk stopped by the bound is dropped and cut into halves (a node
    /// stopped again: `RUSTRED_P_CHUNK_REPEAT_SPLIT` parts). A chunk of one
    /// key stopped by the bound fails the call ([`PError::ChunkOverBound`]);
    /// without isolation it is first retried once after the kept state is
    /// released ([`Self::release_kept`]). Any other error fails the call.
    #[allow(clippy::too_many_arguments)]
    fn run_chunks<T>(
        &self,
        inputs: &[(PresentationId, IntegralKey, Coefficient)],
        chunking: PChunking,
        chunks: Vec<Chunk>,
        mut run: impl FnMut(&Chunk) -> Result<T, PError>,
        encode: impl Fn(&T) -> Vec<u8>,
        decode: impl Fn(&[u8]) -> Result<T, PError>,
        mut absorb: impl FnMut(T) -> Result<(), PError>,
    ) -> Result<Vec<Vec<usize>>, PError> {
        use super::chunking::{ChildOutcome, gib, stopped_by_bound};
        let mut finished_parts: Vec<Vec<usize>> = Vec::new();
        let bound = chunking.memory_bound_bytes;
        let slack = (bound / 50).max(256 << 20);
        let isolated = chunking.isolate;
        let groups: BTreeSet<u64> = chunks
            .iter()
            .flat_map(|chunk| chunk.keys.iter().map(|key| key.group))
            .collect();
        let call_start = super::chunking::anon_bytes().unwrap_or(0);
        eprintln!(
            "rustred p-chunk plan: {} keys in {} groups -> {} chunks (max_keys {}, max_weight {}, bound {:.2} GiB anonymous, \
             guards {:?}, {}); anon at start {:.2} GiB",
            inputs.len(),
            groups.len(),
            chunks.len(),
            if chunking.max_keys == usize::MAX {
                "none (fit-first)".to_owned()
            } else {
                chunking.max_keys.to_string()
            },
            chunking.max_weight,
            gib(bound),
            chunking.guards,
            if isolated {
                "each chunk in its own process"
            } else {
                "in this process"
            },
            gib(call_start),
        );
        let mut report = PChunkReport {
            keys: inputs.len(),
            groups: groups.len(),
            planned: chunks.len(),
            ..PChunkReport::default()
        };
        super::chunking::set_last_report(&report);
        let sampler = super::chunking::AnonSampler::start();
        let mut queue: std::collections::VecDeque<(Chunk, bool)> =
            chunks.into_iter().map(|chunk| (chunk, false)).collect();
        let mut caps: BTreeMap<u64, f64> = BTreeMap::new();
        let mut probed_groups: BTreeSet<u64> = BTreeSet::new();
        let all = std::time::Instant::now();
        enum Outcome<T> {
            Done(T),
            Stopped(String),
            Failed(PError),
        }
        while let Some((chunk, retry)) = queue.pop_front() {
            super::chunking::set_last_report(&report);
            let weight = chunk.weight();
            let group = chunk.keys[0].group;
            // A slice of a node known to fail at this weight is split first.
            if chunk.groups() == 1
                && caps.get(&group).is_some_and(|cap| weight > *cap)
                && let Some((left, right)) = chunk.halves()
            {
                report.presplit += 1;
                queue.push_front((right, false));
                queue.push_front((left, false));
                continue;
            }
            let mut baseline = super::chunking::anon_bytes().unwrap_or(0);
            // A retried single key (in this process): release what the call
            // keeps first, so that a refusal is the key's own.
            if retry {
                eprintln!(
                    "rustred p-chunk kept state before the release: {}",
                    self.retained_state()
                );
                let freed = self.release_kept();
                report.evictions += 1;
                let before = baseline;
                baseline = super::chunking::settle(call_start, slack);
                eprintln!(
                    "rustred p-chunk evict: kept state released ({:.2} GB of programs) before retrying one key: anon \
                     {:.2} -> {:.2} GiB (call start {:.2})",
                    freed as f64 / 1e9,
                    gib(before),
                    gib(baseline),
                    gib(call_start),
                );
            }
            let simulated = chunking
                .test_trip_above_keys
                .filter(|keys| chunk.keys.len() > *keys)
                .map(|_| bound.saturating_add(1));
            sampler.take_peak();
            let started = std::time::Instant::now();
            let mut probed = 0u64;
            let in_process = |run: &mut dyn FnMut(&Chunk) -> Result<T, PError>,
                              probed: &mut u64| {
                let probe = ChunkProbe::new(bound, simulated);
                let result = super::chunking::run_armed(&probe, || run(&chunk));
                if simulated.is_none() {
                    *probed = probe.peak();
                }
                match result {
                    Ok(value) => Outcome::Done(value),
                    Err(error) if probe.tripped() || stopped_by_bound(&error, bound) => {
                        Outcome::Stopped(error.to_string())
                    }
                    Err(error) => Outcome::Failed(error),
                }
            };
            // CH-4: fork only with a watchdog and while no other RustRed call
            // is in progress in this process (a child forked while another
            // thread holds a lock can wait for it for ever).
            let others = super::chunking::other_calls_in_progress();
            let fork = isolated && sampler.has_watchdog() && others == 0;
            if isolated && !fork {
                eprintln!(
                    "rustred p-chunk {}: {}; the chunk runs in this process",
                    report.ran + 1,
                    if sampler.has_watchdog() {
                        format!("{others} other RustRed call(s) in progress in this process")
                    } else {
                        "no watchdog thread".to_owned()
                    }
                );
            }
            let mut way = if fork {
                super::chunking::PChunkWay::Forked
            } else if isolated && sampler.has_watchdog() {
                super::chunking::PChunkWay::InProcessBesideOtherCalls
            } else {
                super::chunking::PChunkWay::InProcess
            };
            let outcome = if fork {
                match super::chunking::run_forked(bound, simulated, &sampler, || {
                    run(&chunk).map(|value| encode(&value))
                }) {
                    Ok(ChildOutcome::Done(bytes)) => Outcome::Done(decode(&bytes)?),
                    Ok(ChildOutcome::Stopped) => {
                        Outcome::Stopped("the bound (in its process)".to_owned())
                    }
                    Ok(ChildOutcome::Lost {
                        stalled: true,
                        detail,
                        ..
                    }) => {
                        eprintln!("rustred p-chunk: {detail}; the chunk runs in this process");
                        way = super::chunking::PChunkWay::InProcessAfterChild;
                        in_process(&mut run, &mut probed)
                    }
                    Ok(ChildOutcome::Lost {
                        signal: Some(9),
                        detail,
                        ..
                    }) => Outcome::Stopped(detail),
                    Ok(ChildOutcome::Lost { detail, .. }) => {
                        eprintln!("rustred p-chunk: {detail}; the chunk runs in this process");
                        way = super::chunking::PChunkWay::InProcessAfterChild;
                        in_process(&mut run, &mut probed)
                    }
                    Ok(ChildOutcome::Failed(text)) => {
                        eprintln!(
                            "rustred p-chunk: a chunk failed in its process ({text}); reproduced here for its typed error"
                        );
                        way = super::chunking::PChunkWay::InProcessAfterChild;
                        in_process(&mut run, &mut probed)
                    }
                    Err(error) => {
                        eprintln!(
                            "rustred p-chunk: fork failed ({error}); the chunk runs in this process"
                        );
                        way = super::chunking::PChunkWay::InProcessAfterChild;
                        in_process(&mut run, &mut probed)
                    }
                }
            } else {
                in_process(&mut run, &mut probed)
            };
            report.ways.push(way);
            let seconds = started.elapsed().as_secs_f64();
            // A simulated reading (tests) is not a measurement.
            let peak = sampler.take_peak().max(probed).max(baseline);
            let after = if way == super::chunking::PChunkWay::Forked {
                super::chunking::anon_bytes().unwrap_or(0)
            } else {
                super::chunking::settle(baseline, slack)
            };
            report.ran += 1;
            report.anon_peak_bytes = report.anon_peak_bytes.max(peak);
            report.over_bound_bytes = report.over_bound_bytes.max(peak.saturating_sub(bound));
            let ran = report.ran;
            let describe = format!(
                "keys={} groups={} first={} depth={} weight={:.4e} anon_start={:.2} anon_peak={:.2} over_bound={:.2} \
                 anon_after={:.2} secs={:.1}",
                chunk.keys.len(),
                chunk.groups(),
                self.chunk_group_name(group),
                chunk.depth,
                weight,
                gib(baseline),
                gib(peak),
                gib(peak.saturating_sub(bound)),
                gib(after),
                seconds,
            );
            match outcome {
                Outcome::Done(value) => {
                    eprintln!("rustred p-chunk {ran} ok {describe} queued={}", queue.len());
                    report.finished += 1;
                    super::chunking::set_last_report(&report);
                    finished_parts.push(chunk_inputs(&chunk));
                    absorb(value)?;
                }
                Outcome::Stopped(why) => {
                    report.stopped += 1;
                    report.lost_millis += (seconds * 1000.0) as u64;
                    super::chunking::set_last_report(&report);
                    // A node stopped again: cut finer when asked
                    // (RUSTRED_P_CHUNK_REPEAT_SPLIT=4).
                    let repeat = chunk.groups() == 1 && caps.contains_key(&group);
                    let parts = if repeat {
                        super::chunking::repeat_split()
                    } else {
                        2
                    };
                    if chunk.groups() == 1 {
                        let cap = caps.entry(group).or_insert(f64::INFINITY);
                        *cap = cap.min(weight / parts as f64);
                    }
                    // Fail fast: the first stop of a chunk of one node runs
                    // its most complex key (the last in plan order) alone
                    // first; the rest is cut as below.
                    let mut chunk = chunk;
                    let mut probe = None;
                    if chunk.groups() == 1
                        && chunk.keys.len() > 1
                        && super::chunking::probe_hardest()
                        && probed_groups.insert(group)
                    {
                        let hardest = chunk.keys.pop().map(|key| Chunk {
                            keys: vec![key],
                            depth: chunk.depth + 1,
                        });
                        report.probes += 1;
                        probe = hardest;
                    }
                    if let Some(probe) = &probe {
                        let (presentation, key, _) = &inputs[probe.keys[0].input];
                        let powers: Vec<String> = key.powers().iter().map(i64::to_string).collect();
                        eprintln!(
                            "rustred p-chunk {ran} over-bound {describe}: the node's most complex key p{}:{} runs alone first",
                            presentation.0,
                            powers.join(","),
                        );
                    }
                    if chunk.keys.len() == 1 && probe.is_some() {
                        queue.push_front((chunk, false));
                        if let Some(probe) = probe {
                            queue.push_front((probe, false));
                        }
                        continue;
                    }
                    if let Some((left, right)) = chunk.halves() {
                        let mut pieces = vec![left, right];
                        if parts == 4 {
                            pieces = pieces
                                .into_iter()
                                .flat_map(|piece| match piece.halves() {
                                    Some((a, b)) => vec![a, b],
                                    None => vec![piece],
                                })
                                .collect();
                        }
                        let sizes: Vec<String> = pieces
                            .iter()
                            .map(|piece| piece.keys.len().to_string())
                            .collect();
                        eprintln!(
                            "rustred p-chunk {ran} over-bound {describe}: cut into {} keys",
                            sizes.join(" + ")
                        );
                        for piece in pieces.into_iter().rev() {
                            queue.push_front((piece, false));
                        }
                        if let Some(probe) = probe {
                            queue.push_front((probe, false));
                        }
                        continue;
                    }
                    if !retry && way != super::chunking::PChunkWay::Forked {
                        eprintln!(
                            "rustred p-chunk {ran} over-bound {describe}: one key, retried after releasing the kept state"
                        );
                        report.retries += 1;
                        queue.push_front((chunk, true));
                        continue;
                    }
                    eprintln!(
                        "rustred p-chunk {ran} over-bound {describe}: one key, the call fails"
                    );
                    let (presentation, key, _) = &inputs[chunk.keys[0].input];
                    return Err(PError::ChunkOverBound(Box::new(PChunkRefusal {
                        presentation: *presentation,
                        family: self
                            .presentations
                            .get(presentation.0 as usize)
                            .map_or_else(|| "?".to_owned(), |p| p.family.name().to_owned()),
                        powers: key.powers().to_vec(),
                        bound_bytes: bound,
                        anon_bytes: peak,
                        baseline_bytes: baseline,
                        detail: format!(
                            "node {}; room under the bound when the key started {:.2} GiB{}; call start {:.2} GiB; \
                             stopped by: {why}",
                            self.chunk_group_name(group),
                            gib(bound.saturating_sub(baseline)),
                            if way == super::chunking::PChunkWay::Forked {
                                " (in its own process)"
                            } else {
                                " (the anonymous memory then includes free memory the allocator keeps from earlier \
                                 chunks)"
                            },
                            gib(call_start),
                        ),
                    })));
                }
                Outcome::Failed(error) => {
                    eprintln!("rustred p-chunk {ran} failed {describe}: {error}");
                    return Err(error);
                }
            }
        }
        super::chunking::set_last_report(&report);
        eprintln!(
            "rustred p-chunk done: {} chunks run, {} stopped by the bound ({:.1} s lost), {} split before running, \
             {} evictions, {} retries, {} probes; anon peak {:.2} GiB, largest excess over the bound {:.2} GiB; {:.1} s",
            report.ran,
            report.stopped,
            report.lost_millis as f64 / 1000.0,
            report.presplit,
            report.evictions,
            report.retries,
            report.probes,
            gib(report.anon_peak_bytes),
            gib(report.over_bound_bytes),
            all.elapsed().as_secs_f64()
        );
        Ok(finished_parts)
    }

    /// chunk1: [`Self::reduce`] split into memory-bounded chunks with the
    /// given setting, whatever [`Self::set_chunking`] says (module
    /// [`super::chunking`]): the terms are those of the whole request (added
    /// exactly, in the same order); the nonzero conditions are the union of
    /// the chunks' (in chunk order or sorted, [`PChunkGuards`]); a key that
    /// alone exceeds the bound fails the call ([`PError::ChunkOverBound`]).
    #[allow(clippy::mutable_key_type)]
    pub fn reduce_chunked(
        &self,
        request: PReductionRequest<'_>,
        chunking: PChunking,
    ) -> Result<PReduction, PError> {
        let _call = super::chunking::PCallGuard::enter();
        let PReductionRequest {
            inputs,
            arithmetic,
            scheduler,
            step_cache,
            uncovered,
            onto_masters,
            limits,
            mut inspector,
        } = request;
        // Retained residual ids are local to a process: a Retain request
        // runs its chunks here.
        let chunking = PChunking {
            isolate: chunking.isolate && uncovered != PUncoveredPolicy::Retain,
            ..chunking
        };
        let loops = self.request_loops(&inputs)?;
        let chunks = self.chunk_plan(&inputs, chunking.max_keys, chunking.max_weight)?;
        let cache_before = super::relation_entries::relation_cache_statistics();
        let mut sum = PChunkSum::new();
        let mut relation_cache = super::relation_entries::RelationCacheStatistics::default();
        let isolated = chunking.isolate;
        let finished = self.run_chunks(
            &inputs,
            chunking,
            chunks,
            |chunk| {
                self.reduce_whole(PReductionRequest {
                    inputs: chunk_inputs(chunk)
                        .into_iter()
                        .map(|input| inputs[input].clone())
                        .collect(),
                    arithmetic,
                    scheduler,
                    step_cache: step_cache.clone(),
                    uncovered,
                    onto_masters,
                    limits,
                    inspector: match inspector.as_mut() {
                        Some(inspector) => Some(&mut **inspector),
                        None => None,
                    },
                })
            },
            |part| {
                let mut writer =
                    crate::reduction::ordered_reduction::step_cache::codec::Writer::default();
                encode_reduction(part, &mut writer);
                writer.bytes
            },
            |bytes| {
                let mut reader =
                    crate::reduction::ordered_reduction::step_cache::codec::Reader::new(bytes);
                let reduction = self.decode_reduction(&mut reader)?;
                chunk_decoded_all(&reader)?;
                Ok(reduction)
            },
            |part| {
                add_relation_cache(&mut relation_cache, &part.relation_cache);
                sum.add(self, &limits, part, true)
            },
        )?;
        super::chunking::set_last_split(if sum.split() {
            vec![(0, cut_digest(&finished))]
        } else {
            Vec::new()
        });
        Ok(sum.into_reduction(
            i64::from(loops),
            chunking.guards,
            if isolated {
                relation_cache
            } else {
                super::relation_entries::relation_cache_statistics().since(&cache_before)
            },
        ))
    }

    /// chunk1: [`Self::reduce_channels_with`] split into memory-bounded
    /// chunks: one plan over the union of the channels' keys; per chunk the
    /// channels restricted to its keys (channels without keys in it left out)
    /// are reduced together; per channel the chunk results are added. Each
    /// channel's guards: its own (per-input mode) or, as without chunking,
    /// those of every chunk's mixed walk.
    #[allow(clippy::mutable_key_type)]
    pub fn reduce_channels_chunked(
        &self,
        channels: Vec<Vec<(PresentationId, IntegralKey, Coefficient)>>,
        template: PReductionRequest<'_>,
        per_input: bool,
        chunking: PChunking,
    ) -> Result<Vec<PReduction>, PError> {
        let _call = super::chunking::PCallGuard::enter();
        let PReductionRequest {
            arithmetic,
            scheduler,
            step_cache,
            uncovered,
            onto_masters,
            limits,
            ..
        } = template;
        let chunking = PChunking {
            isolate: chunking.isolate && uncovered != PUncoveredPolicy::Retain,
            ..chunking
        };
        let count = channels.len();
        let mut owner = Vec::new();
        let mut union = Vec::new();
        for (channel, inputs) in channels.into_iter().enumerate() {
            for input in inputs {
                owner.push(channel);
                union.push(input);
            }
        }
        let loops = self.request_loops(&union)?;
        let chunks = self.chunk_plan(&union, chunking.max_keys, chunking.max_weight)?;
        let cache_before = super::relation_entries::relation_cache_statistics();
        let mut sums: Vec<PChunkSum> = (0..count).map(|_| PChunkSum::new()).collect();
        let mut mixed = PChunkSum::new();
        let mut relation_cache = super::relation_entries::RelationCacheStatistics::default();
        let isolated = chunking.isolate;
        let finished = self.run_chunks(
            &union,
            chunking,
            chunks,
            |chunk| {
                let mut parts: BTreeMap<usize, Vec<(PresentationId, IntegralKey, Coefficient)>> =
                    BTreeMap::new();
                for input in chunk_inputs(chunk) {
                    parts
                        .entry(owner[input])
                        .or_default()
                        .push(union[input].clone());
                }
                let ids: Vec<usize> = parts.keys().copied().collect();
                let template = PReductionRequest {
                    inputs: Vec::new(),
                    arithmetic,
                    scheduler,
                    step_cache: step_cache.clone(),
                    uncovered,
                    onto_masters,
                    limits,
                    inspector: None,
                };
                let reductions = if ids.len() == 1 {
                    vec![self.reduce_whole(PReductionRequest {
                        inputs: parts.into_values().next().unwrap_or_default(),
                        ..template
                    })?]
                } else {
                    self.reduce_channels_plain(
                        parts.into_values().collect(),
                        template,
                        per_input,
                        true,
                    )?
                };
                if reductions.len() != ids.len() {
                    return Err(PError::MalformedLibrary(
                        "chunked channels: wrong channel count".to_owned(),
                    ));
                }
                Ok(ids
                    .into_iter()
                    .zip(reductions)
                    .collect::<Vec<(usize, PReduction)>>())
            },
            |parts| {
                let mut writer =
                    crate::reduction::ordered_reduction::step_cache::codec::Writer::default();
                writer.len(parts.len());
                for (id, part) in parts {
                    writer.len(*id);
                    encode_reduction(part, &mut writer);
                }
                writer.bytes
            },
            |bytes| {
                let mut reader =
                    crate::reduction::ordered_reduction::step_cache::codec::Reader::new(bytes);
                let count = reader.len(usize::MAX >> 1).map_err(chunk_decode)?;
                let mut parts = Vec::with_capacity(count.min(1 << 16));
                for _ in 0..count {
                    let id = reader.len(usize::MAX >> 1).map_err(chunk_decode)?;
                    parts.push((id, self.decode_reduction(&mut reader)?));
                }
                chunk_decoded_all(&reader)?;
                Ok(parts)
            },
            |parts| {
                // The mixed guards of this chunk (its channels' lists united),
                // added to the call's once per chunk.
                let mut chunk_guards = PChunkSum::new();
                for (id, reduction) in parts {
                    if id >= sums.len() {
                        return Err(PError::MalformedLibrary(
                            "chunked channels: a channel out of range".to_owned(),
                        ));
                    }
                    add_relation_cache(&mut relation_cache, &reduction.relation_cache);
                    chunk_guards.add_guards(&reduction.nonzero_conditions)?;
                    sums[id].add(self, &limits, reduction, per_input)?;
                }
                mixed.add_guards(&chunk_guards.guards_in(PChunkGuards::ChunkOrder))?;
                Ok(())
            },
        )?;
        super::chunking::set_last_split(split_cuts(
            &finished,
            &owner,
            count,
            per_input,
            |id| sums[id].split(),
            mixed.split_guards(),
        ));
        let relation_cache = if isolated {
            relation_cache
        } else {
            super::relation_entries::relation_cache_statistics().since(&cache_before)
        };
        let mixed_guards = mixed.guards_in(chunking.guards);
        Ok(sums
            .into_iter()
            .map(|sum| {
                let mut reduction =
                    sum.into_reduction(i64::from(loops), chunking.guards, relation_cache);
                if !per_input {
                    reduction.nonzero_conditions = mixed_guards.clone();
                }
                reduction
            })
            .collect())
    }

    /// chunk1: [`Self::try_reduce_channels_chunked`] after the refusals of
    /// [`Self::try_reduce_channels`]; each chunk's joint run checks its own
    /// echoes ([`PChunkSum`] adds the parts).
    #[allow(clippy::mutable_key_type, clippy::too_many_arguments)]
    fn try_reduce_channels_split(
        &self,
        channels: Vec<Vec<(PresentationId, IntegralKey, Coefficient)>>,
        arithmetic: OrderedWeightArithmetic,
        scheduler: OrderedSchedulerOptions,
        uncovered: PUncoveredPolicy,
        onto_masters: bool,
        limits: ReductionLimits,
        per_input: bool,
        chunking: PChunking,
    ) -> Result<PChannelOutcome, PError> {
        let chunking = PChunking {
            isolate: chunking.isolate && uncovered != PUncoveredPolicy::Retain,
            ..chunking
        };
        let count = channels.len();
        let echoes: Vec<PInputsDigest> = channels
            .iter()
            .map(|inputs| p_inputs_digest(inputs))
            .collect();
        let mut owner = Vec::new();
        let mut union = Vec::new();
        for (channel, inputs) in channels.into_iter().enumerate() {
            for input in inputs {
                owner.push(channel);
                union.push(input);
            }
        }
        let loops = self.request_loops(&union)?;
        let chunks = self.chunk_plan(&union, chunking.max_keys, chunking.max_weight)?;
        let cache_before = super::relation_entries::relation_cache_statistics();
        let mut sums: Vec<PChunkSum> = (0..count).map(|_| PChunkSum::new()).collect();
        let mut mixed = PChunkSum::new();
        let mut figures = vec![(0.0f64, 0usize, 0usize, 0usize); count];
        let (mut walk_seconds, mut guard_seconds, mut union_keys) = (0.0f64, 0.0f64, 0usize);
        let mut declined: Option<PChannelDecline> = None;
        let mut relation_cache = super::relation_entries::RelationCacheStatistics::default();
        let isolated = chunking.isolate;
        let ran = self.run_chunks(
            &union,
            chunking,
            chunks,
            |chunk| {
                let mut parts: BTreeMap<usize, Vec<(PresentationId, IntegralKey, Coefficient)>> =
                    BTreeMap::new();
                for input in chunk_inputs(chunk) {
                    parts
                        .entry(owner[input])
                        .or_default()
                        .push(union[input].clone());
                }
                let ids: Vec<usize> = parts.keys().copied().collect();
                if ids.len() == 1 {
                    let started = std::time::Instant::now();
                    let reduction = self.reduce_whole(PReductionRequest {
                        inputs: parts.into_values().next().unwrap_or_default(),
                        arithmetic,
                        scheduler,
                        step_cache: None,
                        uncovered,
                        onto_masters,
                        limits,
                        inspector: None,
                    })?;
                    return Ok(JointChunk::Replayed {
                        results: vec![JointPart {
                            channel: ids[0],
                            reduction,
                            replay_seconds: 0.0,
                            points: 0,
                            ops: 0,
                            primes: 0,
                        }],
                        union_keys: chunk.keys.len(),
                        walk_seconds: started.elapsed().as_secs_f64(),
                        guard_seconds: 0.0,
                    });
                }
                match self.reduce_channels_joint(
                    parts.into_values().collect(),
                    arithmetic,
                    scheduler,
                    uncovered,
                    onto_masters,
                    limits,
                    per_input,
                    true,
                ) {
                    Ok(replay) => Ok(JointChunk::Replayed {
                        results: replay
                            .results
                            .into_iter()
                            .enumerate()
                            .map(|(j, result)| JointPart {
                                channel: ids[j],
                                reduction: result.reduction,
                                replay_seconds: result.replay_seconds,
                                points: result.points,
                                ops: result.ops,
                                primes: result.primes,
                            })
                            .collect(),
                        union_keys: replay.union_keys,
                        walk_seconds: replay.walk_seconds,
                        guard_seconds: replay.guard_seconds,
                    }),
                    Err(PJointFailure {
                        decline: Some(reason),
                        ..
                    }) => Ok(JointChunk::Declined(remap_decline(reason, &ids))),
                    Err(PJointFailure { error, .. }) => Err(error),
                }
            },
            |chunk| {
                let mut writer = crate::reduction::ordered_reduction::step_cache::codec::Writer::default();
                encode_joint_chunk(chunk, &mut writer);
                writer.bytes
            },
            |bytes| {
                let mut reader = crate::reduction::ordered_reduction::step_cache::codec::Reader::new(bytes);
                let chunk = self.decode_joint_chunk(&mut reader)?;
                chunk_decoded_all(&reader)?;
                Ok(chunk)
            },
            |chunk| match chunk {
                JointChunk::Declined(reason) => {
                    eprintln!(
                        "rustred p-chunk: the joint run of a chunk declined ({}): the call declines",
                        reason.code()
                    );
                    declined = Some(reason);
                    Err(PError::Unsupported("chunked joint call: declined".to_owned()))
                }
                JointChunk::Replayed {
                    results,
                    union_keys: keys,
                    walk_seconds: walk,
                    guard_seconds: guard,
                } => {
                    union_keys += keys;
                    walk_seconds += walk;
                    guard_seconds += guard;
                    let mut chunk_guards = PChunkSum::new();
                    for part in results {
                        if part.channel >= count {
                            return Err(PError::MalformedLibrary(
                                "chunked joint call: a channel out of range".to_owned(),
                            ));
                        }
                        let figure = &mut figures[part.channel];
                        figure.0 += part.replay_seconds;
                        figure.1 += part.points;
                        figure.2 += part.ops;
                        figure.3 += part.primes;
                        add_relation_cache(&mut relation_cache, &part.reduction.relation_cache);
                        chunk_guards.add_guards(&part.reduction.nonzero_conditions)?;
                        sums[part.channel].add(self, &limits, part.reduction, per_input)?;
                    }
                    mixed.add_guards(&chunk_guards.guards_in(PChunkGuards::ChunkOrder))?;
                    Ok(())
                }
            },
        );
        if let Some(reason) = declined {
            return Ok(PChannelOutcome::Declined { reason });
        }
        let finished = ran?;
        super::chunking::set_last_split(split_cuts(
            &finished,
            &owner,
            count,
            per_input,
            |id| sums[id].split(),
            mixed.split_guards(),
        ));
        let relation_cache = if isolated {
            relation_cache
        } else {
            super::relation_entries::relation_cache_statistics().since(&cache_before)
        };
        let mixed_guards = mixed.guards_in(chunking.guards);
        let results = sums
            .into_iter()
            .enumerate()
            .map(|(channel, sum)| {
                let mut reduction =
                    sum.into_reduction(i64::from(loops), chunking.guards, relation_cache);
                if !per_input {
                    reduction.nonzero_conditions = mixed_guards.clone();
                }
                let (replay_seconds, points, ops, primes) = figures[channel];
                PChannelResult {
                    channel,
                    inputs_digest: echoes[channel],
                    reduction,
                    replay_seconds,
                    points,
                    ops,
                    primes,
                }
            })
            .collect();
        Ok(PChannelOutcome::Replayed(PChannelReplay {
            results,
            union_keys,
            walk_seconds,
            guard_seconds,
        }))
    }

    /// chunk1: a joint chunk's outcome as its child process encoded it
    /// ([`encode_joint_chunk`]).
    fn decode_joint_chunk(
        &self,
        reader: &mut crate::reduction::ordered_reduction::step_cache::codec::Reader<'_>,
    ) -> Result<JointChunk, PError> {
        let bound = usize::MAX >> 1;
        let float =
            |reader: &mut crate::reduction::ordered_reduction::step_cache::codec::Reader<'_>| {
                reader.varint().map(f64::from_bits).map_err(chunk_decode)
            };
        let channel =
            |reader: &mut crate::reduction::ordered_reduction::step_cache::codec::Reader<'_>| {
                let value = reader.varint().map_err(chunk_decode)?;
                Ok::<_, PError>(value.checked_sub(1).map(|position| position as usize))
            };
        match reader.u8().map_err(chunk_decode)? {
            0 => {
                let count = reader.len(bound).map_err(chunk_decode)?;
                let mut results = Vec::with_capacity(count.min(1 << 16));
                for _ in 0..count {
                    let channel = reader.len(bound).map_err(chunk_decode)?;
                    let reduction = self.decode_reduction(reader)?;
                    let replay_seconds = float(reader)?;
                    let points = reader.len(bound).map_err(chunk_decode)?;
                    let ops = reader.len(bound).map_err(chunk_decode)?;
                    let primes = reader.len(bound).map_err(chunk_decode)?;
                    results.push(JointPart {
                        channel,
                        reduction,
                        replay_seconds,
                        points,
                        ops,
                        primes,
                    });
                }
                let union_keys = reader.len(bound).map_err(chunk_decode)?;
                let walk_seconds = float(reader)?;
                let guard_seconds = float(reader)?;
                Ok(JointChunk::Replayed {
                    results,
                    union_keys,
                    walk_seconds,
                    guard_seconds,
                })
            }
            1 => Ok(JointChunk::Declined(
                match reader.u8().map_err(chunk_decode)? {
                    0 => PChannelDecline::InputVanishedInMix {
                        channel: channel(reader)?,
                    },
                    1 => PChannelDecline::MixVanishesAtProbes,
                    2 => PChannelDecline::AdjointTail,
                    3 => {
                        let count = reader.len(bound).map_err(chunk_decode)?;
                        let mut keys = Vec::with_capacity(count.min(1 << 16));
                        for _ in 0..count {
                            let length = reader.len(bound).map_err(chunk_decode)?;
                            let bytes = reader.take(length).map_err(chunk_decode)?;
                            let node = String::from_utf8(bytes.to_vec())
                                .map_err(|error| chunk_decode(error.to_string()))?;
                            let presentation = PresentationId(
                                u32::try_from(reader.varint().map_err(chunk_decode)?)
                                    .map_err(|error| chunk_decode(error.to_string()))?,
                            );
                            let length = reader.len(bound).map_err(chunk_decode)?;
                            let mut powers = Vec::with_capacity(length.min(64));
                            for _ in 0..length {
                                powers.push(reader.zigzag().map_err(chunk_decode)?);
                            }
                            keys.push(POutsideKey {
                                node,
                                presentation,
                                powers,
                            });
                        }
                        PChannelDecline::OutsideCertified { keys }
                    }
                    4 => {
                        let channel = channel(reader)?;
                        let replay = reader.u8().map_err(chunk_decode)? != 0;
                        PChannelDecline::MixErasureFails { channel, replay }
                    }
                    other => return Err(chunk_decode(format!("decline tag {other}"))),
                },
            )),
            other => Err(chunk_decode(format!("joint chunk tag {other}"))),
        }
    }

    /// chunk1: a chunk's result as its child process encoded it
    /// ([`encode_reduction`]); coefficients in this library's variable map.
    fn decode_reduction(
        &self,
        reader: &mut crate::reduction::ordered_reduction::step_cache::codec::Reader<'_>,
    ) -> Result<PReduction, PError> {
        let bound = usize::MAX >> 1;
        let template = &self.context.template().numerator;
        let coefficient =
            |reader: &mut crate::reduction::ordered_reduction::step_cache::codec::Reader<'_>| {
                let numerator = reader.polynomial(template).map_err(chunk_decode)?;
                let denominator = reader.polynomial(template).map_err(chunk_decode)?;
                Ok::<_, PError>(Coefficient {
                    numerator,
                    denominator,
                })
            };
        let string =
            |reader: &mut crate::reduction::ordered_reduction::step_cache::codec::Reader<'_>| {
                let length = reader.len(bound).map_err(chunk_decode)?;
                let bytes = reader.take(length).map_err(chunk_decode)?;
                String::from_utf8(bytes.to_vec()).map_err(|error| chunk_decode(error.to_string()))
            };
        let dimension = reader.zigzag().map_err(chunk_decode)?;
        let count = reader.len(bound).map_err(chunk_decode)?;
        let mut terms = Vec::with_capacity(count.min(1 << 20));
        for _ in 0..count {
            let basis = match reader.u8().map_err(chunk_decode)? {
                0 => PBasis::Unit,
                1 => PBasis::Master(string(reader)?),
                2 => PBasis::Residual(PTerminalId(
                    u32::try_from(reader.varint().map_err(chunk_decode)?)
                        .map_err(|error| chunk_decode(error.to_string()))?,
                )),
                other => return Err(chunk_decode(format!("basis tag {other}"))),
            };
            let pairs = reader.len(bound).map_err(chunk_decode)?;
            let mut exponents = Vec::with_capacity(pairs.min(64));
            for _ in 0..pairs {
                let m = i8::try_from(reader.zigzag().map_err(chunk_decode)?)
                    .map_err(|error| chunk_decode(error.to_string()))?;
                let e = i16::try_from(reader.zigzag().map_err(chunk_decode)?)
                    .map_err(|error| chunk_decode(error.to_string()))?;
                exponents.push((m, e));
            }
            let tag = GammaTag::from_pairs(exponents)?;
            terms.push(PTerm {
                basis,
                tag,
                coefficient: coefficient(reader)?,
            });
        }
        let count = reader.len(bound).map_err(chunk_decode)?;
        let mut nonzero_conditions = Vec::with_capacity(count.min(1 << 20));
        for _ in 0..count {
            nonzero_conditions.push(coefficient(reader)?);
        }
        let mut counts = [0usize; 3];
        for count in &mut counts {
            *count = reader.len(bound).map_err(chunk_decode)?;
        }
        let mut progress = CandidateOrderedReductionProgress::default();
        for field in progress_fields(&mut progress) {
            *field = reader.len(bound).map_err(chunk_decode)?;
        }
        let count = reader.len(bound).map_err(chunk_decode)?;
        let mut outside_certified = Vec::with_capacity(count.min(1 << 16));
        for _ in 0..count {
            let node = string(reader)?;
            let presentation = PresentationId(
                u32::try_from(reader.varint().map_err(chunk_decode)?)
                    .map_err(|error| chunk_decode(error.to_string()))?,
            );
            let length = reader.len(bound).map_err(chunk_decode)?;
            let mut powers = Vec::with_capacity(length.min(64));
            for _ in 0..length {
                powers.push(reader.zigzag().map_err(chunk_decode)?);
            }
            outside_certified.push(POutsideKey {
                node,
                presentation,
                powers,
            });
        }
        let mut relation_cache = super::relation_entries::RelationCacheStatistics::default();
        for field in relation_cache_fields(&mut relation_cache) {
            *field = reader.varint().map_err(chunk_decode)?;
        }
        Ok(PReduction {
            dimension,
            terms,
            nonzero_conditions,
            statistics: PStatistics {
                work: ReductionStatistics::from_work_counts(counts),
                progress,
            },
            outside_certified,
            relation_cache,
        })
    }

    /// The one loop count of a request; `0` for no input.
    fn request_loops(
        &self,
        inputs: &[(PresentationId, IntegralKey, Coefficient)],
    ) -> Result<u8, PError> {
        self.loops_of(inputs.iter().map(|(id, ..)| *id))
    }

    /// The one loop count of the inputs on these presentations (`0` for
    /// none).
    fn loops_of(&self, ids: impl Iterator<Item = PresentationId>) -> Result<u8, PError> {
        let mut loops = None;
        for id in ids {
            let presentation = self.presentations.get(id.0 as usize).ok_or_else(|| {
                PError::Unsupported(format!(
                    "input on presentation {}, which this library does not have",
                    id.0
                ))
            })?;
            if *loops.get_or_insert(presentation.loops) != presentation.loops {
                return Err(PError::MixedDimension);
            }
        }
        Ok(loops.unwrap_or(0))
    }

    fn plain_basis(terminal: PTerminalId) -> PBasis {
        if terminal == PTerminalId(0) {
            PBasis::Unit
        } else {
            PBasis::Residual(terminal)
        }
    }

    /// Plan convention C3: `(eps G(1,1))^-1` is the tag
    /// `{(+1,-1),(-1,-2),(-2,+1)}` times `(d-3)`. Tags are absolute on both sides
    /// of [`PBasisMap::map`]: it receives the tag of the term, scheme included,
    /// and each tag it returns is taken as it stands, so a map adds its own
    /// factors to the tag it was given. Every terminal goes through the map,
    /// `Unit` (terminal 0) included. A row without terms is refused, because a
    /// terminal that drops out unnoticed is a silent zero; a terminal that
    /// really vanishes returns a term with a zero coefficient.
    fn onto_masters(
        &self,
        loops: u8,
        raw: Vec<(PTerminalId, GammaTag, Coefficient)>,
        limits: &ReductionLimits,
        terms: &mut PTermSum,
    ) -> Result<(), PError> {
        let context = &self.context;
        let exact = limits.exact_algebra;
        let algebra = |error| PError::Engine(ReductionError::ExactAlgebra(error));
        let l = i16::from(loops);
        let scheme = GammaTag::from_pairs([(1, -l), (-1, -2 * l), (-2, l)])?;
        let d = context.parameter("d").ok_or(PError::ContextMismatch)?;
        let d_minus_3 = context
            .try_sub(&d, &context.integer(3), exact)
            .map_err(algebra)?;
        let mut factor = context.one();
        for _ in 0..loops {
            factor = context
                .try_mul(&factor, &d_minus_3, exact)
                .map_err(algebra)?;
        }
        for (terminal, tag, coefficient) in raw {
            let tag = tag.add(&scheme);
            // A saturated exponent never leaves the engine.
            tag.encode_dense(&mut Vec::new())?;
            let coefficient = context
                .try_mul(&coefficient, &factor, exact)
                .map_err(algebra)?;
            // vk5l WP1: a retained key has no basis row: it stays residual.
            let Some(map) = self
                .basis_map
                .as_ref()
                .filter(|_| (terminal.0 as usize) < self.terminals.len())
            else {
                terms.add(self, Self::plain_basis(terminal), tag, coefficient, limits)?;
                continue;
            };
            let row = map.map(terminal, &tag)?;
            if row.is_empty() {
                return Err(PError::MalformedLibrary(format!(
                    "the basis map has no row for terminal {}",
                    terminal.0
                )));
            }
            for term in row {
                if !context.contains(&term.coefficient) {
                    return Err(PError::ContextMismatch);
                }
                term.tag.encode_dense(&mut Vec::new())?;
                let value = context
                    .try_mul(&coefficient, &term.coefficient, exact)
                    .map_err(algebra)?;
                terms.add(self, term.basis, term.tag, value, limits)?;
            }
        }
        Ok(())
    }

    /// The binding of this program's step cache: one cache serves every loop
    /// count of the program.
    pub fn step_cache_binding(&self) -> Result<OrderedStepCacheBinding, PError> {
        Ok(OrderedStepCacheBinding::new(
            OrderedStepCacheAdapter::PropagatorLibrary,
            self.step_identity(),
            &self.context,
            Some(UnresolvedPolicy::Reject),
        ))
    }
}

fn chunk_decode(detail: impl Into<String>) -> PError {
    PError::MalformedLibrary(format!(
        "chunked call: a chunk's result does not decode: {}",
        detail.into()
    ))
}

/// chunk1: the inputs of a chunk in the call's order (so that a call of
/// one chunk hands the engine its inputs as given).
fn chunk_inputs(chunk: &Chunk) -> Vec<usize> {
    let mut inputs: Vec<usize> = chunk.keys.iter().map(|key| key.input).collect();
    inputs.sort_unstable();
    inputs
}

/// chunk1: the CUT of a split result ([`super::chunking::PChunkReport::cuts`]):
/// blake3 over `rustred.p-chunk-cut.v1`, then one line per finished chunk
/// with the result's input positions in it (as given to the call, sorted,
/// comma-separated), chunks ordered by their smallest position. Two results
/// of the same cut had the same chunk key sets.
fn cut_digest(parts: &[Vec<usize>]) -> String {
    let mut parts: Vec<&Vec<usize>> = parts.iter().filter(|part| !part.is_empty()).collect();
    parts.sort();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"rustred.p-chunk-cut.v1\n");
    for part in parts {
        let line: Vec<String> = part.iter().map(usize::to_string).collect();
        hasher.update(line.join(",").as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex().to_string()
}

/// chunk1: the split results of a channel call and their cuts. Per input:
/// channel `j` is split when its sum has several chunks, its cut over its
/// own input positions; mixed guards: every channel is split when the call
/// had several chunks, the cut over the positions of the union of the
/// channels (in channel order).
fn split_cuts(
    finished: &[Vec<usize>],
    owner: &[usize],
    count: usize,
    per_input: bool,
    split: impl Fn(usize) -> bool,
    mixed_split: bool,
) -> Vec<(usize, String)> {
    if !per_input {
        if !mixed_split {
            return Vec::new();
        }
        let cut = cut_digest(finished);
        return (0..count).map(|id| (id, cut.clone())).collect();
    }
    let mut offsets = vec![0usize; count];
    for (position, &channel) in owner.iter().enumerate() {
        if channel < count && (position == 0 || owner[position - 1] != channel) {
            offsets[channel] = position;
        }
    }
    (0..count)
        .filter(|&id| split(id))
        .map(|id| {
            let parts: Vec<Vec<usize>> = finished
                .iter()
                .map(|part| {
                    part.iter()
                        .filter(|&&input| owner[input] == id)
                        .map(|&input| input - offsets[id])
                        .collect()
                })
                .collect();
            (id, cut_digest(&parts))
        })
        .collect()
}

/// chunk1: one chunk of a chunked [`PLibrary::try_reduce_channels`].
enum JointChunk {
    Replayed {
        results: Vec<JointPart>,
        union_keys: usize,
        walk_seconds: f64,
        guard_seconds: f64,
    },
    Declined(PChannelDecline),
}

/// chunk1: a channel's part of a joint chunk (`channel`: the call's position).
struct JointPart {
    channel: usize,
    reduction: PReduction,
    replay_seconds: f64,
    points: usize,
    ops: usize,
    primes: usize,
}

/// chunk1: a decline of a chunk's joint run with the call's channel positions.
fn remap_decline(reason: PChannelDecline, ids: &[usize]) -> PChannelDecline {
    let position = |channel: Option<usize>| channel.and_then(|j| ids.get(j).copied());
    match reason {
        PChannelDecline::InputVanishedInMix { channel } => PChannelDecline::InputVanishedInMix {
            channel: position(channel),
        },
        PChannelDecline::MixErasureFails { channel, replay } => PChannelDecline::MixErasureFails {
            channel: position(channel),
            replay,
        },
        other => other,
    }
}

/// chunk1: a joint chunk's outcome for the pipe of its child process.
fn encode_joint_chunk(
    chunk: &JointChunk,
    writer: &mut crate::reduction::ordered_reduction::step_cache::codec::Writer,
) {
    let channel = |writer: &mut crate::reduction::ordered_reduction::step_cache::codec::Writer,
                   channel: Option<usize>| {
        writer.varint(channel.map_or(0, |position| position as u64 + 1));
    };
    match chunk {
        JointChunk::Replayed {
            results,
            union_keys,
            walk_seconds,
            guard_seconds,
        } => {
            writer.u8(0);
            writer.len(results.len());
            for part in results {
                writer.len(part.channel);
                encode_reduction(&part.reduction, writer);
                writer.varint(part.replay_seconds.to_bits());
                writer.len(part.points);
                writer.len(part.ops);
                writer.len(part.primes);
            }
            writer.len(*union_keys);
            writer.varint(walk_seconds.to_bits());
            writer.varint(guard_seconds.to_bits());
        }
        JointChunk::Declined(reason) => {
            writer.u8(1);
            match reason {
                PChannelDecline::InputVanishedInMix { channel: position } => {
                    writer.u8(0);
                    channel(writer, *position);
                }
                PChannelDecline::MixVanishesAtProbes => writer.u8(1),
                PChannelDecline::AdjointTail => writer.u8(2),
                PChannelDecline::OutsideCertified { keys } => {
                    writer.u8(3);
                    writer.len(keys.len());
                    for key in keys {
                        writer.len(key.node.len());
                        writer.raw(key.node.as_bytes());
                        writer.varint(u64::from(key.presentation.0));
                        writer.len(key.powers.len());
                        for &power in &key.powers {
                            writer.zigzag(power);
                        }
                    }
                }
                PChannelDecline::MixErasureFails {
                    channel: position,
                    replay,
                } => {
                    writer.u8(4);
                    channel(writer, *position);
                    writer.u8(u8::from(*replay));
                }
            }
        }
    }
}

/// chunk1: a chunk's encoded result was read to its end (a reduction is
/// followed by the next one in a channel chunk: the check is the caller's).
fn chunk_decoded_all(
    reader: &crate::reduction::ordered_reduction::step_cache::codec::Reader<'_>,
) -> Result<(), PError> {
    if reader.is_empty() {
        Ok(())
    } else {
        Err(chunk_decode("trailing bytes"))
    }
}

/// chunk1: the counters of [`CandidateOrderedReductionProgress`] a chunk's
/// result carries (those [`super::chunking::merge_progress`] adds).
fn progress_fields(progress: &mut CandidateOrderedReductionProgress) -> [&mut usize; 15] {
    [
        &mut progress.input_keys,
        &mut progress.terminal_keys,
        &mut progress.emitted_terms,
        &mut progress.merged_terms,
        &mut progress.cancelled_terms,
        &mut progress.terminal_merges,
        &mut progress.terminal_cancellations,
        &mut progress.processed_keys,
        &mut progress.step_cache_hits,
        &mut progress.step_cache_misses,
        &mut progress.peak_frontier_keys,
        &mut progress.peak_frontier_coefficient_monomials,
        &mut progress.peak_terminal_coefficient_monomials,
        &mut progress.completed_phases,
        &mut progress.total_phases,
    ]
}

fn relation_cache_fields(
    statistics: &mut super::relation_entries::RelationCacheStatistics,
) -> [&mut u64; 9] {
    [
        &mut statistics.shipped_hits,
        &mut statistics.cache_hits,
        &mut statistics.misses,
        &mut statistics.inserts,
        &mut statistics.inserts_skipped_cap,
        &mut statistics.foreign,
        &mut statistics.corrupt,
        &mut statistics.bytes_written,
        &mut statistics.over_table_hits,
    ]
}

fn add_relation_cache(
    total: &mut super::relation_entries::RelationCacheStatistics,
    part: &super::relation_entries::RelationCacheStatistics,
) {
    let mut part = *part;
    for (total, part) in relation_cache_fields(total)
        .into_iter()
        .zip(relation_cache_fields(&mut part))
    {
        *total = total.saturating_add(*part);
    }
}

/// chunk1: a chunk's result for its parent process ([`PLibrary::decode_reduction`]):
/// exact coefficients through the step cache's polynomial codec.
fn encode_reduction(
    reduction: &PReduction,
    writer: &mut crate::reduction::ordered_reduction::step_cache::codec::Writer,
) {
    let coefficient =
        |writer: &mut crate::reduction::ordered_reduction::step_cache::codec::Writer,
         value: &Coefficient| {
            writer.polynomial(&value.numerator);
            writer.polynomial(&value.denominator);
        };
    let string = |writer: &mut crate::reduction::ordered_reduction::step_cache::codec::Writer,
                  text: &str| {
        writer.len(text.len());
        writer.raw(text.as_bytes());
    };
    writer.zigzag(reduction.dimension);
    writer.len(reduction.terms.len());
    for term in &reduction.terms {
        match &term.basis {
            PBasis::Unit => writer.u8(0),
            PBasis::Master(name) => {
                writer.u8(1);
                string(writer, name);
            }
            PBasis::Residual(id) => {
                writer.u8(2);
                writer.varint(u64::from(id.0));
            }
        }
        let exponents = term.tag.exponents();
        writer.len(exponents.len());
        for &(m, e) in exponents {
            writer.zigzag(i64::from(m));
            writer.zigzag(i64::from(e));
        }
        coefficient(writer, &term.coefficient);
    }
    writer.len(reduction.nonzero_conditions.len());
    for condition in &reduction.nonzero_conditions {
        coefficient(writer, condition);
    }
    for count in reduction.statistics.work.work_counts() {
        writer.len(count);
    }
    let mut progress = reduction.statistics.progress;
    for field in progress_fields(&mut progress) {
        writer.len(*field);
    }
    writer.len(reduction.outside_certified.len());
    for key in &reduction.outside_certified {
        string(writer, &key.node);
        writer.varint(u64::from(key.presentation.0));
        writer.len(key.powers.len());
        for &power in &key.powers {
            writer.zigzag(power);
        }
    }
    let mut relation_cache = reduction.relation_cache;
    for field in relation_cache_fields(&mut relation_cache) {
        writer.varint(*field);
    }
}

/// chunk1: the exact sum of the results of a chunked call: terms added per
/// basis and tag with the engine's own [`merge`] (a sum that cancels leaves
/// no term), guards united (first occurrence kept), outside keys united,
/// work counters summed and peaks the largest.
struct PChunkSum {
    terms: BTreeMap<(PBasisOrder, GammaTag), Coefficient>,
    guards: Vec<Coefficient>,
    index: crate::reduction::guard_union::GuardIndex,
    /// Guard lists added; with one, `first` is returned verbatim.
    parts: usize,
    first: Vec<Coefficient>,
    /// Chunk results added ([`Self::add`]).
    chunks: usize,
    outside: BTreeSet<POutsideKey>,
    work: ReductionStatistics,
    progress: CandidateOrderedReductionProgress,
}

impl PChunkSum {
    fn new() -> Self {
        Self {
            terms: BTreeMap::new(),
            guards: Vec::new(),
            index: crate::reduction::guard_union::GuardIndex::new(),
            parts: 0,
            first: Vec::new(),
            chunks: 0,
            outside: BTreeSet::new(),
            work: ReductionStatistics::default(),
            progress: CandidateOrderedReductionProgress::default(),
        }
    }

    fn add_guards(&mut self, conditions: &[Coefficient]) -> Result<(), PError> {
        self.parts += 1;
        if self.parts == 1 {
            self.first = conditions.to_vec();
        }
        for condition in conditions {
            self.index
                .intern(&mut self.guards, condition, |_| Ok(()))
                .map_err(PError::Engine)?;
        }
        Ok(())
    }

    /// Whether this sum adds the results of more than one chunk.
    fn split(&self) -> bool {
        self.chunks > 1
    }

    /// Whether this sum's guards unite more than one list.
    fn split_guards(&self) -> bool {
        self.parts > 1
    }

    fn add(
        &mut self,
        library: &PLibrary,
        limits: &ReductionLimits,
        part: PReduction,
        guards: bool,
    ) -> Result<(), PError> {
        self.chunks += 1;
        for term in part.terms {
            merge(
                library.coefficient_context(),
                limits,
                &mut self.terms,
                (PBasisOrder::of(term.basis), term.tag),
                term.coefficient,
            )?;
        }
        if guards {
            self.add_guards(&part.nonzero_conditions)?;
        }
        self.outside.extend(part.outside_certified);
        self.work.merge_work(part.statistics.work);
        super::chunking::merge_progress(&mut self.progress, &part.statistics.progress);
        Ok(())
    }

    /// The united guards: one chunk's verbatim (its single run's order);
    /// several chunks' in first-occurrence order, or sorted ([`PChunkGuards`]).
    fn guards_in(&self, order: PChunkGuards) -> Vec<Coefficient> {
        if self.parts == 1 {
            return self.first.clone();
        }
        let mut guards = self.guards.clone();
        if order == PChunkGuards::Sorted {
            guards.sort_by(super::chunking::condition_order);
        }
        guards
    }

    fn into_reduction(
        self,
        dimension: i64,
        order: PChunkGuards,
        relation_cache: super::relation_entries::RelationCacheStatistics,
    ) -> PReduction {
        let nonzero_conditions = self.guards_in(order);
        PReduction {
            dimension,
            terms: PTermSum(self.terms).into_terms(),
            nonzero_conditions,
            statistics: PStatistics {
                work: self.work,
                progress: self.progress,
            },
            outside_certified: self.outside.into_iter().collect(),
            relation_cache,
        }
    }
}

/// Output terms collected by basis and tag.
#[derive(Default)]
struct PTermSum(BTreeMap<(PBasisOrder, GammaTag), Coefficient>);

/// `PBasis` in output order: `Unit`, masters by name, residuals by id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PBasisOrder {
    Unit,
    Master(PMasterName),
    Residual(PTerminalId),
}

impl PBasisOrder {
    fn of(basis: PBasis) -> Self {
        match basis {
            PBasis::Unit => Self::Unit,
            PBasis::Master(name) => Self::Master(name),
            PBasis::Residual(id) => Self::Residual(id),
        }
    }

    fn into_basis(self) -> PBasis {
        match self {
            Self::Unit => PBasis::Unit,
            Self::Master(name) => PBasis::Master(name),
            Self::Residual(id) => PBasis::Residual(id),
        }
    }
}

impl PTermSum {
    fn add(
        &mut self,
        library: &PLibrary,
        basis: PBasis,
        tag: GammaTag,
        coefficient: Coefficient,
        limits: &ReductionLimits,
    ) -> Result<(), PError> {
        let basis = match basis {
            PBasis::Unit => PBasisOrder::Unit,
            PBasis::Master(name) => PBasisOrder::Master(name),
            PBasis::Residual(id) => PBasisOrder::Residual(id),
        };
        merge(
            library.coefficient_context(),
            limits,
            &mut self.0,
            (basis, tag),
            coefficient,
        )
    }

    fn into_terms(self) -> Vec<PTerm> {
        self.0
            .into_iter()
            .map(|((basis, tag), coefficient)| PTerm {
                basis: match basis {
                    PBasisOrder::Unit => PBasis::Unit,
                    PBasisOrder::Master(name) => PBasis::Master(name),
                    PBasisOrder::Residual(id) => PBasis::Residual(id),
                },
                tag,
                coefficient,
            })
            .collect()
    }
}

/// Collects one program; `build` checks it as a whole. The terminal id 0 is
/// [`PTerminal::Unit`] from the start.
pub struct PLibraryBuilder {
    context: CoefficientContext,
    scope: RangeInclusive<u8>,
    presentations: Vec<Arc<Presentation>>,
    topology: Option<Arc<Dag>>,
    census: Option<CompactCensus>,
    owners: BTreeMap<OwnerClassId, POwner>,
    edge_maps: Vec<EdgeMap>,
    terminals: Vec<PTerminal>,
    residuals: BTreeMap<(OwnerClassId, IntegralKey), PTerminalId>,
    basis_map: Option<Arc<dyn PBasisMap>>,
    /// owner1 (r5): extra residual terminals mapped onto the original ones
    /// before any output names them ([`super::terminal_map`]).
    terminal_map: Option<Arc<super::terminal_map::PTerminalMap>>,
    rule_orders: BTreeMap<OwnerClassId, Arc<PRuleOrder>>,
    ordering: Option<String>,
    revision: Option<String>,
    saved_routes: Option<Arc<PSavedRoutes>>,
    saved_orbits: Option<Arc<PSavedOrbits>>,
    open_nodes: BTreeMap<OwnerClassId, POpenNode>,
}

/// vk5l WP2: keys a rule-chain search of a recipe failure may expand.
pub const RECIPE_CHAIN_BUDGET: usize = 200_000;

/// p5l-library-6: the identity key of a package content revision.
pub const P_PACKAGE_REVISION_KEY: &str = "P_PACKAGE_REVISION";

/// Batch 5 (Tier A): computes a package's content digest from its files
/// ([`PLibrary::set_content_computer`]).
type PContentComputer = Box<dyn Fn() -> Result<String, String> + Send + Sync>;

/// The content digest of a package as its loader recorded it
/// ([`PLibrary::content_digest`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PContentDigest {
    /// `blake3:<64 hex digits>`.
    pub digest: String,
    /// `true`: the loader recomputed the digest from the package's files and
    /// it equals the manifest's (the content check was on); `false`: the
    /// digest the manifest records, not recomputed.
    pub verified: bool,
}

fn malformed(detail: impl Into<String>) -> PError {
    PError::MalformedLibrary(detail.into())
}

/// `mask` has no bit beyond the first `slots <= 64` axes.
fn on_slots(mask: u64, slots: usize) -> bool {
    mask.checked_shr(slots as u32).is_none_or(|rest| rest == 0)
}

impl PLibraryBuilder {
    /// Add the next presentation: `p.id` must be its index, and `p` a valid
    /// presentation in the library's context and within its scope.
    pub fn add_presentation(&mut self, p: Presentation) -> Result<PresentationId, PError> {
        let index = u32::try_from(self.presentations.len())
            .map_err(|_| malformed("too many presentations"))?;
        if p.id != PresentationId(index) {
            return Err(malformed(format!(
                "presentation id {} added at index {index}",
                p.id.0
            )));
        }
        if !p
            .family
            .coefficient_context()
            .has_same_variable_map(&self.context)
        {
            return Err(PError::ContextMismatch);
        }
        if !self.scope.contains(&p.loops) {
            return Err(malformed(format!(
                "a {}-loop presentation in scope {:?}",
                p.loops, self.scope
            )));
        }
        p.validate()?;
        let id = p.id;
        self.presentations.push(Arc::new(p));
        Ok(id)
    }

    pub fn set_topology(&mut self, dag: Arc<Dag>) -> Result<(), PError> {
        if self.topology.replace(dag).is_some() {
            return Err(malformed("the topology is set twice"));
        }
        Ok(())
    }

    pub fn set_census(&mut self, census: PCensus) -> Result<(), PError> {
        self.set_census_compact(CompactCensus::new(census)?)
    }

    /// memlow2: [`Self::set_census`] of a census already in its compact form
    /// (the loader decodes `census.rrbin` straight into it).
    pub fn set_census_compact(&mut self, census: CompactCensus) -> Result<(), PError> {
        if self.census.replace(census).is_some() {
            return Err(malformed("the census is set twice"));
        }
        Ok(())
    }

    pub fn add_owner(&mut self, owner: POwnerSpec) -> Result<(), PError> {
        self.insert_owner(POwner::new(owner))
    }

    /// [`Self::add_owner`] with `program` in place of the one `lane_program`
    /// would build: fake lanes and `OwnerProgram::Missing` of hand-built test
    /// libraries; assembly and the loader use `add_owner`.
    #[doc(hidden)]
    pub fn add_owner_with_program(
        &mut self,
        owner: POwnerSpec,
        program: OwnerProgram,
    ) -> Result<(), PError> {
        self.insert_owner(POwner::seeded(owner, program))
    }

    fn insert_owner(&mut self, owner: POwner) -> Result<(), PError> {
        let class = owner.spec.class;
        if self.owners.contains_key(&class) {
            return Err(malformed(format!("two owners of class {:016x}", class.0)));
        }
        self.owners.insert(class, owner);
        Ok(())
    }

    /// Verify `map` against its presentations, already added, and add it.
    pub fn add_edge_map(&mut self, map: EdgeMap) -> Result<usize, PError> {
        let presentation = |id: PresentationId| {
            self.presentations
                .get(id.0 as usize)
                .ok_or_else(|| malformed(format!("edge map names presentation {}", id.0)))
        };
        verify_edge_map(presentation(map.parent)?, presentation(map.child)?, &map)?;
        self.edge_maps.push(map);
        Ok(self.edge_maps.len() - 1)
    }

    /// The id of `terminal`; an equal terminal keeps its id.
    pub fn add_terminal(&mut self, terminal: PTerminal) -> Result<PTerminalId, PError> {
        let PTerminal::Residual { owner, key } = &terminal else {
            return Ok(PTerminalId(0));
        };
        let residual = (*owner, key.clone());
        if let Some(&id) = self.residuals.get(&residual) {
            return Ok(id);
        }
        let id = u32::try_from(self.terminals.len())
            .ok()
            .filter(|&id| id < PTerminalCodec::ID_LIMIT)
            .map(PTerminalId)
            .ok_or_else(|| malformed("too many terminals"))?;
        self.terminals.push(terminal);
        self.residuals.insert(residual, id);
        Ok(id)
    }

    pub fn set_basis_map(&mut self, map: Arc<dyn PBasisMap>) -> Result<(), PError> {
        if self.basis_map.replace(map).is_some() {
            return Err(malformed("the basis map is set twice"));
        }
        Ok(())
    }

    /// owner1 (r5): the terminal map of a package with extra residual
    /// terminals ([`super::terminal_map`]); it joins the identity. Check it
    /// against the built library with
    /// [`super::terminal_map::PTerminalMap::check_library`].
    pub fn set_terminal_map(
        &mut self,
        map: Arc<super::terminal_map::PTerminalMap>,
    ) -> Result<(), PError> {
        if self.terminal_map.replace(map).is_some() {
            return Err(malformed("the terminal map is set twice"));
        }
        Ok(())
    }

    /// Check the program as a whole: one context `{d}`, a non-empty scope of
    /// `L >= 1`, one canonical key per class id, every census class with exactly
    /// its owner record, and every reference resolved:
    /// - presentations: `Induced` names a top and a mask on its slots; a
    ///   `NodeRef` names a topology node with its graph key;
    /// - census: supports lie on the slots and contain the forced axes; a class
    ///   records the `t` and `eps_lines` of its owner sector, whose own fate is
    ///   not `Zero` and no other class; routes are unimodular and go to a known
    ///   class with the loop counts of both presentations; class nodes exist in
    ///   the topology;
    /// - owners: the node is the one of the class record, edge maps exist and
    ///   leave the owner's presentation, terminals exist and a residual is the
    ///   owner's own;
    /// - residual terminals name a known class, with a key of the arity of its
    ///   owner presentation.
    ///
    /// Lane roles are not read here: the steps check them (`check_*_contract`).
    /// p artefact v2: the explicit rule orders of the library's Custom owners
    /// and the ordering's heuristic name, which joins the identity as
    /// `,P_ORDERING_VERSION=<P_ORDERING_VERSION>:<heuristic>`. Every order must
    /// name a Custom owner; each is checked against its payload when the
    /// owner's program is built (fail closed).
    pub fn set_ordering(
        &mut self,
        heuristic: &str,
        orders: BTreeMap<OwnerClassId, PRuleOrder>,
    ) -> Result<(), PError> {
        if heuristic.is_empty()
            || !heuristic
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(malformed(format!("ordering heuristic name {heuristic:?}")));
        }
        for class in orders.keys() {
            match self.owners.get(class) {
                Some(owner) if owner.spec.lane == OwnerLane::Custom => {}
                // M5 no6: the Custom fallback payload of a Scheme owner.
                Some(owner)
                    if owner.spec.lane == OwnerLane::Scheme && owner.spec.payload.is_some() => {}
                _ => {
                    return Err(malformed(format!(
                        "a rule order for {:016x}, which is no Custom owner",
                        class.0
                    )));
                }
            }
        }
        self.rule_orders = orders.into_iter().map(|(c, o)| (c, Arc::new(o))).collect();
        self.ordering = Some(format!("{}:{heuristic}", super::P_ORDERING_VERSION));
        Ok(())
    }

    /// p5l-library-6: the package content revision, a plain name
    /// (`[A-Za-z0-9._-]+`, no digest): two packages of one textual identity but
    /// different content (a single-swap hybrid and its base) get different
    /// revisions, so different identities and step-cache bindings.
    pub fn set_revision(&mut self, name: &str) -> Result<(), PError> {
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(malformed(format!("package revision name {name:?}")));
        }
        self.revision = Some(name.to_owned());
        Ok(())
    }

    /// vk5l WP1 (plan VK5L §3.6, decision Q8): declare the node of owner
    /// `class` NOT CLOSED (its owner is added as usual, typically with an
    /// `OwnerProgram::Missing` program): any key reaching it is
    /// [`PError::NodeNotClosed`] naming `node` and `status`. Not part of the
    /// identity (it changes no value: such a key never reduces).
    pub fn declare_open_node(
        &mut self,
        class: OwnerClassId,
        node: &str,
        status: &str,
    ) -> Result<(), PError> {
        if node.is_empty() {
            return Err(malformed("an open node without a name"));
        }
        let open = POpenNode {
            node: node.to_owned(),
            status: status.to_owned(),
        };
        if self.open_nodes.contains_key(&class) {
            return Err(malformed(format!(
                "the open node of class {:016x} is declared twice",
                class.0
            )));
        }
        self.open_nodes.insert(class, open);
        Ok(())
    }

    /// p artefact v2: saved route verifications (`routes.rrbin`). Values do
    /// not depend on them (a restored map is the verified one), so they are
    /// not part of the identity.
    pub fn set_saved_routes(&mut self, routes: PSavedRoutes) {
        self.saved_routes = Some(Arc::new(routes));
    }

    /// p artefact v2: saved automorphism groups (`orbits.rrbin`). Values do
    /// not depend on them (they only spare the run-time search of orbit
    /// canonicalisation), so they are not part of the identity.
    pub fn set_saved_orbits(&mut self, orbits: PSavedOrbits) {
        self.saved_orbits = Some(Arc::new(orbits));
    }

    pub fn build(mut self) -> Result<PLibrary, PError> {
        if self.context.parameter_names() != ["d"] {
            return Err(PError::ContextMismatch);
        }
        if self.scope.is_empty() || *self.scope.start() == 0 {
            return Err(malformed(format!(
                "scope {:?}, a non-empty scope of L >= 1 is required",
                self.scope
            )));
        }
        let census = self.census.take().ok_or_else(|| malformed("no census"))?;
        census.check_class_ids()?;
        self.check_presentations()?;
        self.check_classes(&census)?;
        self.check_sectors(&census)?;
        self.check_owners(&census)?;
        self.check_terminals(&census)?;
        if let Some(class) = self
            .open_nodes
            .keys()
            .find(|class| !self.owners.contains_key(class))
        {
            return Err(malformed(format!(
                "the open node of class {:016x} has no owner",
                class.0
            )));
        }
        let mut tops = BTreeMap::new();
        for presentation in &self.presentations {
            if let PresentationKind::Top { name } = &presentation.kind
                && tops.insert(name.clone(), presentation.id).is_some()
            {
                return Err(malformed(format!("two top presentations named {name}")));
            }
        }
        // owner1 (r5): the terminal map's test-only control is read here.
        let has_terminal_map = self.terminal_map.is_some();
        // Default on when the groups are saved (P_ORBIT_CANON_WITH_SAVED_ORBITS).
        let orbit_default = if self.saved_orbits.is_some() {
            P_ORBIT_CANON_WITH_SAVED_ORBITS
        } else {
            P_ORBIT_CANON_DEFAULT
        };
        let max_loops = *self.scope.end();
        Ok(PLibrary {
            context: self.context,
            scope: self.scope,
            presentations: self.presentations,
            tops,
            owners: self.owners,
            census: Arc::new(census),
            census_full: std::sync::OnceLock::new(),
            topology: self.topology,
            edge_maps: self.edge_maps,
            terminals: self.terminals,
            basis_map: self.basis_map,
            terminal_map: self.terminal_map,
            rule_orders: self.rule_orders,
            ordering: self.ordering,
            revision: self.revision,
            saved_routes: self.saved_routes,
            saved_orbits: self.saved_orbits,
            program_budget: PProgramBudget::from_env(max_loops),
            open_nodes: self.open_nodes,
            orbit_required: Default::default(),
            retained: Default::default(),
            source: OnceLock::new(),
            content: OnceLock::new(),
            computed_content: OnceLock::new(),
            content_computer: OnceLock::new(),
            engine: super::memo::Memo::new(),
            terminal_map_off: AtomicBool::new(
                has_terminal_map && super::terminal_map::control_off_from_env(),
            ),
            orbit_canonicalization: AtomicBool::new(orbit_default),
            route_canonicalization: AtomicBool::new(route_canonicalization_default()),
            orbit_prefer_high: AtomicBool::new(true),
            scheme_certificates_trusted: AtomicBool::new(false),
            chunking: std::sync::RwLock::new(None),
            route_classes: OnceLock::new(),
        })
    }

    fn presentation(&self, id: PresentationId) -> Result<&Presentation, PError> {
        self.presentations
            .get(id.0 as usize)
            .map(Arc::as_ref)
            .ok_or_else(|| malformed(format!("unknown presentation {}", id.0)))
    }

    fn node(&self, index: NodeIndex) -> Result<&NodeInfo, PError> {
        let dag = self
            .topology
            .as_ref()
            .ok_or_else(|| malformed(format!("node {} without a topology", index.0)))?;
        dag.nodes
            .get(index.0 as usize)
            .ok_or_else(|| malformed(format!("node {} is not in the topology", index.0)))
    }

    /// `support` of presentation `id`, whose forced axes it must contain.
    fn sector_presentation(
        &self,
        id: PresentationId,
        support: u64,
    ) -> Result<&Presentation, PError> {
        let presentation = self.presentation(id)?;
        let forced = presentation.forced_axes();
        if !on_slots(support, presentation.slots.len()) || support & forced != forced {
            return Err(malformed(format!(
                "support {support:#x} of presentation {}, forced axes {forced:#x}",
                id.0
            )));
        }
        Ok(presentation)
    }

    fn check_presentations(&self) -> Result<(), PError> {
        for presentation in &self.presentations {
            if let Some(node) = &presentation.node
                && self.node(node.index)?.key.0 != node.graph_key
            {
                return Err(malformed(format!(
                    "presentation {} has another graph key than node {}",
                    presentation.id.0, node.index.0
                )));
            }
            if let PresentationKind::Induced { top, mask } = presentation.kind {
                let source = self.presentation(top)?;
                if !matches!(source.kind, PresentationKind::Top { .. })
                    || !on_slots(mask, source.slots.len())
                {
                    return Err(malformed(format!(
                        "presentation {} is induced by mask {mask:#x} of presentation {}",
                        presentation.id.0, top.0
                    )));
                }
            }
        }
        Ok(())
    }

    fn check_classes(&self, census: &CompactCensus) -> Result<(), PError> {
        for (class, record) in census.classes() {
            let label = record.key.label();
            let owner = self
                .owners
                .get(class)
                .ok_or_else(|| malformed(format!("class {label} has no owner record")))?;
            let (presentation, support) = record.owner;
            if owner.spec.presentation != presentation {
                return Err(malformed(format!(
                    "class {label} is owned by presentation {}, its owner record says {}",
                    presentation.0, owner.spec.presentation.0
                )));
            }
            let sector = self.sector_presentation(presentation, support)?;
            let lines = sector
                .lines()
                .filter(|&(slot, _)| support >> slot & 1 == 1)
                .count();
            let eps_lines = sector.forced_axes().count_ones();
            if (usize::from(record.t), u32::from(record.eps_lines)) != (lines, eps_lines) {
                return Err(malformed(format!(
                    "class {label} records {} lines, {} on eps axes; its owner sector has {lines}, {eps_lines}",
                    record.t, record.eps_lines
                )));
            }
            for &node in record.node.iter().chain(&record.nodes) {
                self.node(node)?;
            }
            if owner.spec.node != record.node {
                return Err(malformed(format!(
                    "class {label} is at node {:?}, its owner record says {:?}",
                    record.node, owner.spec.node
                )));
            }
            match census.fate(record.owner.0, record.owner.1) {
                None => {}
                Some(CensusFate::Owner { class: routed, .. }) if routed == *class => {}
                Some(fate) => {
                    let fate = match fate {
                        CensusFate::Zero => PSectorFate::Zero,
                        CensusFate::Owner { class, map, .. } => PSectorFate::Owner {
                            class,
                            map: map.clone(),
                        },
                    };
                    return Err(malformed(format!(
                        "the owner sector of class {label} has the fate {fate:?}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// After [`Self::check_classes`]: class owners exist.
    fn check_sectors(&self, census: &CompactCensus) -> Result<(), PError> {
        for ((id, support), index) in census.iter() {
            let source = self.sector_presentation(id, support)?;
            let Some((_, class, map)) = index.and_then(|index| census.owner(index)) else {
                continue;
            };
            let class = &class;
            let record = census.classes().get(class).ok_or_else(|| {
                malformed(format!(
                    "sector ({}, {support:#x}) routes to the unknown class {:016x}",
                    id.0, class.0
                ))
            })?;
            let target = self.presentation(record.owner.0)?;
            if (map.loops_in, map.loops_out) != (source.loops, target.loops) {
                return Err(malformed(format!(
                    "sector ({}, {support:#x}) routes {} -> {} loops, not {} -> {}",
                    id.0, map.loops_in, map.loops_out, source.loops, target.loops
                )));
            }
            if !map.is_unimodular() {
                return Err(malformed(format!(
                    "the route of sector ({}, {support:#x}) is not unimodular: {map:?}",
                    id.0
                )));
            }
        }
        Ok(())
    }

    /// After [`Self::check_classes`]: an owner's node is its class's, which exists.
    fn check_owners(&self, census: &CompactCensus) -> Result<(), PError> {
        for (class, owner) in &self.owners {
            let spec = &owner.spec;
            if !census.classes().contains_key(class) {
                return Err(malformed(format!(
                    "owner of class {:016x} outside the census",
                    class.0
                )));
            }
            for &edge in &spec.edge_maps {
                let map = self
                    .edge_maps
                    .get(edge)
                    .ok_or_else(|| malformed(format!("owner names edge map {edge}")))?;
                if map.parent != spec.presentation {
                    return Err(malformed(format!(
                        "an owner on presentation {} names edge map {edge} of presentation {}",
                        spec.presentation.0, map.parent.0
                    )));
                }
            }
            for terminal in &spec.terminals {
                match self.terminals.get(terminal.0 as usize) {
                    None => {
                        return Err(malformed(format!("owner names terminal {}", terminal.0)));
                    }
                    Some(PTerminal::Residual { owner, .. }) if owner != class => {
                        return Err(malformed(format!(
                            "the owner of class {:016x} names terminal {}, a residual of class {:016x}",
                            class.0, terminal.0, owner.0
                        )));
                    }
                    Some(_) => {}
                }
            }
        }
        Ok(())
    }

    /// After [`Self::check_classes`]: class owners exist.
    fn check_terminals(&self, census: &CompactCensus) -> Result<(), PError> {
        for terminal in &self.terminals {
            let PTerminal::Residual { owner, key } = terminal else {
                continue;
            };
            let record = census.classes().get(owner).ok_or_else(|| {
                malformed(format!(
                    "a residual terminal of the unknown class {:016x}",
                    owner.0
                ))
            })?;
            let arity = self.presentation(record.owner.0)?.slots.len();
            if key.powers().len() != arity {
                return Err(malformed(format!(
                    "a residual key of class {} has {} slots, not {arity}",
                    record.key.label(),
                    key.powers().len()
                )));
            }
        }
        Ok(())
    }
}
