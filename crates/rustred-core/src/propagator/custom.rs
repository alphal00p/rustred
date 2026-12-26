//! Custom owners: `CustomStep<M>` over generated candidate programs (owner: M2-T7c rr-custom).
//!
//! A Custom owner is one owner support of a presentation whose rules SpIRed
//! generated all-rank (no numerator cap): NO (`nostar0`, integer) and the eps
//! kite `t1star05` at `L <= 3`. Its payload is the generated candidate bundle
//! of exactly the raw charts of that support (plan M2 sec.3.4): one chart for
//! an integer owner, all `2^j` charts of the `j` eps axes for an eps owner,
//! whose order program must carry two-sided data on every eps axis.
//!
//! The application crate generates candidate bundles; this module reads them
//! with the bundle's one decoder ([`super::bundle_wire`], shared with the
//! application's codec), so that the library can build a Custom owner from
//! bytes alone ([`build_custom_step`], used by assembly and the loader through
//! `programs::lane_program`). The bundle's family must be the presentation's
//! family. Nothing goes through the bundle loader's admission: it refuses eps
//! families by design, and the p-only constructor
//! (`CandidateOwnerContext::try_new_p`) admits them.
//!
//! The hard false-knock-out guard ([`check_custom_owner`]) runs at generation
//! (`rustred_app::application::propagator::generate_custom_owner`) and again on
//! every build: `lp_count >= 1` with no residual is refused, an eps owner needs
//! two-sided axes exactly on its eps axes and every raw chart, and the meta must
//! describe the payload. The residuals of an eps owner sit at `n = 1` on every
//! eps axis (plan M2 sec.3.4, Forcer's master position).
//!
//! [`CustomStep`] runs one rule of its owner per step through the candidate
//! owner step (`solver::owner_step::apply_prepared_owner`): children of the
//! owner support are Apply keys of the same owner, any other child is a Route
//! key of the presentation (a subsector, resolved by the census), and a
//! residual is the owner's terminal. Coefficients are exact elements of
//! `Q(d)`, the library's context; the Ordered engine carries them under any
//! weight arithmetic (exact or `Z_p(d)`), there is no other path. Charts are
//! prepared on first use ([`build_custom_step`]) or all at build
//! ([`build_custom_step_prepared`], used at generation).
//!
//! [`custom_payload_rules`] lists a payload's rules with their coefficients as
//! text, and [`custom_payload_dump`] writes them as one canonical text that
//! does not depend on the process symbol table (unlike the payload bytes).
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::sync::Arc;

use crate::algebra::{Coefficient, PlainText};
use crate::family::{IntegralFamilyLimits, IntegralKey};
use crate::persistence::{
    BinaryIoLimits, CoefficientId, LazyDecodedCoefficientTable, NativeFamilyRecord,
    ProgramEnvelope, SectionTag,
};
use crate::reduction::{ReductionError, ReductionLimits, ReductionRequest, ReductionStatistics};
use crate::sector::{Mask, OrderingPolicy, zero};
use crate::solver::owner_step::{AppliedOwnerStep, apply_prepared_owner, owner_ordering};
use crate::solver::{
    CandidateOwnerContext, CandidateOwnerInput, CandidateOwnerPrograms, CandidateOwnerScope,
    CandidateReductionError, DeferredCandidateOwnerDescriptor, DeferredCandidateOwnerLoader,
    DeferredCandidateOwnerPrograms, FiniteCasePolicy,
};

use super::bundle_wire::{
    BundleWireError, CANDIDATE_BUNDLE_SCHEMA, CANDIDATE_BUNDLE_STATUS,
    DISPATCH_CANDIDATE_BUNDLE_SCHEMA, IntegralRecord, ProgramRecord, Restore, RuleRecord,
    StoredProgram, candidate_sections, decode_family_record, decode_program_record,
    storage_variables, validate_dispatch, validate_rule_ids, validate_sectors,
};
use super::certified_keys::CertifiedKeySet;
use super::error::PError;
use super::lane::OwnerLane;
use super::library::{CustomOwnerMeta, PTerminal};
use super::presentation::{Presentation, PresentationKind};
use super::recipes::{
    PChainLink, POutsidePolicy, RecipeDispatch, RecipeDispatchOrder, outside_policy_of,
};
use super::step::{PChild, PKeyView, PLaneStep, POrderKey, PStage, PStepContext, PStepOut};
use super::table_import::BoxedNodeRecord;
use super::{OwnerClassId, PTerminalId, PresentationId};

/// Bundle schemas a payload may carry: the generated candidate bundle without
/// and with a rule-dispatch table, as [`super::bundle_wire`] defines them (the
/// application's codec writes them). Legacy v1 bundles have no order program.
pub const CUSTOM_PAYLOAD_SCHEMAS: [&str; 3] = [
    CANDIDATE_BUNDLE_SCHEMA,
    DISPATCH_CANDIDATE_BUNDLE_SCHEMA,
    super::bundle_wire::FEATURES_CANDIDATE_BUNDLE_SCHEMA,
];
/// First line of [`custom_payload_dump`]; bump it when the dump's text changes.
pub const CUSTOM_PAYLOAD_DUMP_VERSION: &str = "rustred.p-custom-payload-dump.v1";
/// Unrestricted solver policies: the default numerical depth, or an explicit
/// one, without a numerator cap or finite retention.
const DEFAULT_SOLVER_POLICY: &str = "ordinary-source-port-default-v1";
const DEPTH_POLICY: (&str, &str) = ("ordinary-source-port-numerical-depth-", "-v1");
/// Batch 6 (guard fix, D1 for bundles): the guard version a bundle's rules were
/// generated with, as a suffix of `solver_policy`. Rules generated with the
/// witness-pole guards (guard version 2, `SectorConfig::witness_guards`) carry
/// it; a policy without it is guard version 1 (pre-fix generation). Every
/// payload reader accepts both (shipped payloads are evaluated as before);
/// generation readers that compare the saved policy with the current request
/// (checkpoint resume, owner sets) see a different string and refuse pre-fix
/// shards; mixed owner sets are refused by the policy-equality check.
pub const BUNDLE_GUARD_TAG: &str = "+witness-guards-v2";
/// The guard version of rules generated by this build (= the node table's
/// `guard_version` with witness guards on).
pub const BUNDLE_GUARD_VERSION: u32 = 2;

/// The guard version a `solver_policy` records and the policy without its
/// guard tag (absent tag = guard version 1).
pub fn bundle_guard_version(policy: &str) -> (u32, &str) {
    match policy.strip_suffix(BUNDLE_GUARD_TAG) {
        Some(base) => (BUNDLE_GUARD_VERSION, base),
        None => (1, policy),
    }
}
/// Structural allocation allowance of one payload's records (t162-export:
/// 8 GiB; the program record of a full boxed 5L node exceeds 1 GiB).
const MAX_RECORD_BYTES: usize = match 1usize.checked_shl(33) {
    Some(bytes) => bytes,
    None => usize::MAX,
};

fn payload_error(detail: impl fmt::Display) -> PError {
    PError::MalformedLibrary(format!("custom payload: {detail}"))
}

/// A refused payload record; a resource refusal stays an engine resource error.
fn wire_error(error: BundleWireError) -> PError {
    match error.resource_limit_error() {
        Some(resource) => PError::Engine(resource.clone().into()),
        None => payload_error(error),
    }
}

fn mask(bits: &[bool]) -> u64 {
    bits.iter()
        .enumerate()
        .filter(|&(_, &active)| active)
        .fold(0, |mask, (slot, _)| mask | 1 << slot)
}

fn bits(mask: u64, arity: usize) -> Vec<bool> {
    (0..arity).map(|slot| mask >> slot & 1 == 1).collect()
}

/// The structure of a payload, checked before any coefficient is read.
struct Structure<'a> {
    envelope: ProgramEnvelope<'a>,
    family: NativeFamilyRecord,
    program: ProgramRecord,
    ordering: OrderingPolicy,
}

fn read_structure(payload: &[u8]) -> Result<Structure<'_>, PError> {
    let envelope = candidate_sections(payload, BinaryIoLimits::default()).map_err(wire_error)?;
    let section = |tag| envelope.section(tag).expect("checked section");
    let program = match decode_program_record(section(SectionTag::PROGRAM), MAX_RECORD_BYTES)
        .map_err(wire_error)?
    {
        StoredProgram::Current(program) => program,
        StoredProgram::Legacy(program) => {
            return Err(payload_error(format!(
                "schema {:?}, expected one of {CUSTOM_PAYLOAD_SCHEMAS:?}",
                program.schema
            )));
        }
    };
    let family =
        decode_family_record(section(SectionTag::FAMILY), MAX_RECORD_BYTES).map_err(wire_error)?;
    let ordering = validate(&program)?;
    if family.arity() != program.root_sector.len() {
        return Err(payload_error("family and root arities differ"));
    }
    Ok(Structure {
        envelope,
        family,
        program,
        ordering,
    })
}

/// Unrestricted search: no numerator cap, no finite retention.
fn unrestricted(policy: &str) -> bool {
    let (_, policy) = bundle_guard_version(policy);
    let (prefix, suffix) = DEPTH_POLICY;
    policy == DEFAULT_SOLVER_POLICY
        || policy
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(suffix))
            .is_some_and(|depth| !depth.is_empty() && depth.bytes().all(|b| b.is_ascii_digit()))
}

/// The Custom owner's checks of a program (all-rank, an order, at least one
/// chart) on top of the shape checks every bundle reader applies; returns its
/// mathematical order.
fn validate(program: &ProgramRecord) -> Result<OrderingPolicy, PError> {
    if program.status != CANDIDATE_BUNDLE_STATUS {
        return Err(payload_error(format!("status {:?}", program.status)));
    }
    if !unrestricted(&program.solver_policy) {
        return Err(PError::Unsupported(format!(
            "custom payload: solver policy {:?} is not all-rank",
            program.solver_policy
        )));
    }
    if program.permutation.is_some() {
        return Err(payload_error("a legacy permutation instead of an order"));
    }
    let arity = program.root_sector.len();
    if arity == 0 || arity > 64 {
        return Err(payload_error(format!("arity {arity}")));
    }
    let ordering =
        OrderingPolicy::try_from_stable_id(&program.integral_order).map_err(payload_error)?;
    match ordering.program() {
        Some(order) if order.arity() != arity => {
            return Err(payload_error("the order program has another arity"));
        }
        None if ordering != OrderingPolicy::SpiredUncutV1 => {
            return Err(payload_error(
                "an order that is neither SpIRed nor a program",
            ));
        }
        _ => {}
    }
    // An imported table's payload descends in the table's own slot order.
    super::table_import::enforce_slot_order(
        &program.family_source,
        &program.integral_order,
        arity,
    )?;
    validate_dispatch(program).map_err(wire_error)?;
    validate_sectors(program, |_| Ok::<_, BundleWireError>(())).map_err(wire_error)?;
    if program.sectors.is_empty() {
        return Err(payload_error("no chart"));
    }
    Ok(ordering)
}

// ----- summary and meta -----

/// One solved raw chart of a payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomChartSummary {
    /// Slots of positive power.
    pub chart: u64,
    pub rules: usize,
    pub residuals: Vec<Vec<i64>>,
}

/// What a payload holds, read from its structure alone (no coefficient).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomPayloadSummary {
    pub schema: String,
    pub family_fingerprint: String,
    pub arity: usize,
    /// The owner support: the generation root.
    pub support: u64,
    /// Two-sided axes of the order program (none without a program).
    pub two_sided_axes: u64,
    /// Stable id of the generation order, the runtime descent order.
    pub ordering: String,
    pub charts: Vec<CustomChartSummary>,
}

impl CustomPayloadSummary {
    pub fn rules(&self) -> usize {
        self.charts.iter().map(|chart| chart.rules).sum()
    }

    /// Every residual key, chart by chart.
    pub fn residual_keys(&self) -> Vec<Vec<i64>> {
        let residuals = self.charts.iter().flat_map(|chart| &chart.residuals);
        residuals.cloned().collect()
    }

    /// The owner record of this payload under the LP count `lp_count`.
    pub fn meta(&self, lp_count: u32) -> Result<CustomOwnerMeta, PError> {
        let residuals = u32::try_from(self.residual_keys().len())
            .map_err(|_| payload_error("too many residuals"))?;
        let mut charts: Vec<u64> = self.charts.iter().map(|chart| chart.chart).collect();
        charts.sort_unstable();
        Ok(CustomOwnerMeta {
            lp_count,
            residuals,
            two_sided_axes: self.two_sided_axes,
            charts,
        })
    }
}

/// Read the structure of a payload: charts, rule counts, residual keys, order.
/// Nothing is imported into Symbolica.
pub fn inspect_custom_payload(payload: &[u8]) -> Result<CustomPayloadSummary, PError> {
    let structure = read_structure(payload)?;
    let program = &structure.program;
    let arity = program.root_sector.len();
    let two_sided_axes = structure
        .ordering
        .program()
        .map_or(0, |order| mask(order.two_sided()));
    Ok(CustomPayloadSummary {
        schema: program.schema.clone(),
        family_fingerprint: program.family_fingerprint.clone(),
        arity,
        support: mask(&program.root_sector),
        two_sided_axes,
        ordering: program.integral_order.clone(),
        charts: program
            .sectors
            .iter()
            .map(|sector| CustomChartSummary {
                chart: mask(&sector.sector),
                rules: sector.rules.len(),
                residuals: sector
                    .finite_residuals
                    .iter()
                    .map(|residual| residual.values.iter().map(|&v| i64::from(v)).collect())
                    .collect(),
            })
            .collect(),
    })
}

/// boxed-node: the box record of a payload imported from a boxed table, or
/// `None`. Read from the program record's leading provenance strings only
/// (no rule, no coefficient is decoded: cheap on a multi-GB payload).
pub fn custom_payload_boxed_node(payload: &[u8]) -> Result<Option<BoxedNodeRecord>, PError> {
    super::table_import::boxed_node_of_source(&custom_payload_family_source(payload)?)
}

/// vk5l WP2: the provenance text (`family_source`) of a payload's program
/// record, read without decoding the rules (box record, certified set and
/// recipe bundle lines).
pub fn custom_payload_family_source(payload: &[u8]) -> Result<String, PError> {
    /// The leading fields every program record schema shares.
    #[derive(bincode::Decode)]
    struct ProvenancePrefix {
        _schema: String,
        _status: String,
        _solver_policy: String,
        family_source: String,
    }
    let envelope = candidate_sections(payload, BinaryIoLimits::default()).map_err(wire_error)?;
    let program = envelope
        .section(SectionTag::PROGRAM)
        .ok_or_else(|| payload_error("no program section"))?;
    let (prefix, _): (ProvenancePrefix, usize) =
        super::bundle_wire::decode_record(program, MAX_RECORD_BYTES).map_err(wire_error)?;
    Ok(prefix.family_source)
}

/// The owner support of a Custom presentation: the sector of an induced
/// presentation, every line otherwise.
pub fn custom_owner_support(presentation: &Presentation) -> u64 {
    match presentation.kind {
        PresentationKind::Induced { mask, .. } => mask,
        _ => presentation
            .lines()
            .fold(0, |mask, (slot, _)| mask | 1 << slot),
    }
}

/// Every raw chart of `support`: its slots outside `forced` active, each
/// forced axis either active (`n >= 1`) or not (`n <= 0`); ascending.
pub fn custom_owner_charts(support: u64, forced: u64) -> Vec<u64> {
    let free = support & !forced;
    let axes: Vec<u32> = (0..64).filter(|&slot| forced >> slot & 1 == 1).collect();
    let mut charts: Vec<u64> = (0..1_u64 << axes.len())
        .map(|bits| {
            axes.iter()
                .enumerate()
                .filter(|&(bit, _)| bits >> bit & 1 == 1)
                .fold(free, |chart, (_, &axis)| chart | 1 << axis)
        })
        .collect();
    charts.sort_unstable();
    charts
}

/// The hard false-knock-out guard and the chart rule of plan M2 sec.3.4 on an
/// owner record of `presentation`:
/// - `lp_count >= 1` with no residual is a false knock-out
///   ([`PError::Generation`]);
/// - an eps owner without two-sided axes is [`PError::Unsupported`]; its
///   two-sided axes must be exactly its eps (forced) axes, and an integer
///   owner has none;
/// - the charts are every raw chart of the owner support, and lie on the
///   presentation's lines.
pub fn check_custom_owner(
    presentation: &Presentation,
    meta: &CustomOwnerMeta,
) -> Result<(), PError> {
    if meta.lp_count >= 1 && meta.residuals == 0 {
        return Err(PError::Generation(format!(
            "false knock-out guard: LP={}, residuals=0",
            meta.lp_count
        )));
    }
    let forced = presentation.forced_axes();
    if forced != 0 && meta.two_sided_axes == 0 {
        return Err(PError::Unsupported(
            "eps custom owner requires two-sided axes".to_owned(),
        ));
    }
    if meta.two_sided_axes != forced {
        return Err(PError::Generation(format!(
            "two-sided axes {:#x} differ from the eps axes {forced:#x} of presentation {}",
            meta.two_sided_axes, presentation.id.0
        )));
    }
    let lines = presentation
        .lines()
        .fold(0_u64, |mask, (slot, _)| mask | 1 << slot);
    let support = meta
        .charts
        .iter()
        .fold(forced, |support, chart| support | chart);
    if meta.charts.is_empty() || support & !lines != 0 {
        return Err(PError::Generation(format!(
            "custom owner charts {:x?} on the lines {lines:#x} of presentation {}",
            meta.charts, presentation.id.0
        )));
    }
    let expected = custom_owner_charts(support, forced);
    if meta.charts != expected {
        return Err(PError::Generation(format!(
            "custom owner charts {:x?}, every raw chart of support {support:#x} is {expected:x?}",
            meta.charts
        )));
    }
    Ok(())
}

// ----- the decoded program -----

/// A payload bound to its presentation's family, with its coefficients.
/// t162-export: the coefficient table stays ENCODED (a non-retaining lazy
/// table): each read decodes its frame, nothing is cached, so the loaded form
/// holds only the prepared (interned) coefficients, never the decoded table.
struct Decoded {
    program: ProgramRecord,
    ordering: OrderingPolicy,
    table: LazyDecodedCoefficientTable,
}

impl fmt::Debug for Decoded {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Decoded")
            .field("charts", &self.program.sectors.len())
            .field("ordering", &self.program.integral_order)
            .field("coefficients", &self.table.len())
            .finish()
    }
}

/// Diagnostic (engine-line on-demand assessment): `RUSTRED_P_PAYLOAD_PROFILE=1`
/// prints where a payload's first use spends time and memory (stderr).
fn payload_profile() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RUSTRED_P_PAYLOAD_PROFILE").is_ok_and(|v| v == "1"))
}

fn rss_gb() -> f64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|statm| statm.split_whitespace().nth(1)?.parse::<f64>().ok())
        .map_or(0.0, |pages| pages * 4096.0 / 1e9)
}

/// Decode a payload with its coefficients, bound to `presentation`'s family
/// and arity; without a presentation, to the family the payload records.
fn decode(presentation: Option<&Presentation>, payload: &[u8]) -> Result<Decoded, PError> {
    let profile = payload_profile();
    let (started, rss0) = (
        std::time::Instant::now(),
        if profile { rss_gb() } else { 0.0 },
    );
    let Structure {
        envelope,
        family,
        program,
        ordering,
    } = read_structure(payload)?;
    if let Some(presentation) = presentation {
        let arity = presentation.slots.len();
        if program.root_sector.len() != arity {
            return Err(payload_error(format!(
                "arity {}, presentation {} has {arity} slots",
                program.root_sector.len(),
                presentation.id.0
            )));
        }
    }
    let section = |tag| {
        envelope
            .section(tag)
            .map(Arc::<[u8]>::from)
            .ok_or_else(|| payload_error("expected a generated candidate binary program"))
    };
    let (structure_s, rss1) = (
        started.elapsed().as_secs_f64(),
        if profile { rss_gb() } else { 0.0 },
    );
    let section_bytes = |tag| envelope.section(tag).map_or(0, <[u8]>::len);
    let table = LazyDecodedCoefficientTable::new(
        section(SectionTag::SYMBOLICA_STATE)?,
        section(SectionTag::COEFFICIENTS)?,
        BinaryIoLimits::default(),
    )
    .map_err(payload_error)?
    .without_retention();
    if profile {
        let rules: Vec<&RuleRecord> = program
            .sectors
            .iter()
            .flat_map(|sector| &sector.rules)
            .collect();
        let terms: usize = rules.iter().map(|rule| rule.rhs.len()).sum();
        let conditions: usize = rules
            .iter()
            .map(|rule| {
                rule.case.equations.len() + rule.exclusions.iter().map(Vec::len).sum::<usize>()
            })
            .sum();
        let mut sizes: Vec<usize> = rules.iter().map(|rule| rule.rhs.len()).collect();
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        let top20: usize = sizes.iter().take(20).sum();
        eprintln!(
            "payload-profile decode: payload {} B, PROGRAM {} B, COEFFICIENTS {} B, STATE {} B; charts {}, rules {}, rhs terms {}, \
             top-20 rules {} terms ({:.1} %), largest {:?}; case/exception conditions {}; coefficients {}; structure {:.2} s \
             (rss {:.2} -> {:.2} GB), coefficient table {:.2} s (rss -> {:.2} GB)",
            payload.len(),
            section_bytes(SectionTag::PROGRAM),
            section_bytes(SectionTag::COEFFICIENTS),
            section_bytes(SectionTag::SYMBOLICA_STATE),
            program.sectors.len(),
            rules.len(),
            terms,
            top20,
            100.0 * top20 as f64 / terms.max(1) as f64,
            &sizes[..sizes.len().min(5)],
            conditions,
            table.len(),
            structure_s,
            rss0,
            rss1,
            started.elapsed().as_secs_f64() - structure_s,
            rss_gb(),
        );
    }
    for rule in program.sectors.iter().flat_map(|sector| &sector.rules) {
        validate_rule_ids(rule, table.len()).map_err(wire_error)?;
    }
    let rebuilt = family
        .to_family_with(
            |id| table.coefficient(id).map(|value| value.as_ref().clone()),
            IntegralFamilyLimits::default(),
            BinaryIoLimits::default(),
        )
        .map_err(payload_error)?;
    let fingerprint = presentation.map_or_else(
        || program.family_fingerprint.clone(),
        |presentation| presentation.family.fingerprint().to_owned(),
    );
    if rebuilt.fingerprint() != fingerprint || program.family_fingerprint != fingerprint {
        return Err(payload_error(format!(
            "generated for family {}, the family is {fingerprint}{}",
            program.family_fingerprint,
            presentation.map_or_else(String::new, |presentation| format!(
                " (presentation {})",
                presentation.id.0
            ))
        )));
    }
    Ok(Decoded {
        program,
        ordering,
        table,
    })
}

fn invalid(detail: impl fmt::Display) -> CandidateReductionError {
    CandidateReductionError::InvalidInput(format!("custom payload: {detail}"))
}

/// A chart that does not restore; a resource refusal stays one.
fn restore_error(error: BundleWireError) -> CandidateReductionError {
    match error.resource_limit_error() {
        Some(resource) => ReductionError::from(resource.clone()).into(),
        None => invalid(error),
    }
}

/// batch 12c (on-demand step 3): whether p library payload rules keep their
/// right-hand sides lazy (restored and prepared at a rule's first use);
/// `RUSTRED_P_RULE_BODIES=eager` prepares every rule of a chart at its first
/// use, as before.
fn rule_bodies_lazy() -> bool {
    #[cfg(test)]
    if let Some(lazy) = RULE_BODIES_OVERRIDE.with(std::cell::Cell::get) {
        return lazy;
    }
    static LAZY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LAZY.get_or_init(|| std::env::var("RUSTRED_P_RULE_BODIES").map_or(true, |v| v != "eager"))
}

#[cfg(test)]
thread_local! {
    /// Tests: lazy (`Some(true)`) or eager rule bodies on this thread.
    pub(crate) static RULE_BODIES_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Lazy rule bodies loaded in this process (diagnostic and tests).
pub(crate) static RULE_BODY_LOADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// batch 12c: the lazy rule bodies of one chart of a decoded payload (keeps
/// the decoded payload: rule records + on-demand coefficient table).
struct ChartBodies<const N: usize> {
    decoded: Arc<Decoded>,
    ordinal: usize,
    context: Arc<CandidateOwnerContext<N>>,
    variables: Vec<symbolica::poly::PolyVariable>,
    /// memlow1: the polynomials of this chart's loaded bodies, shared.
    interner: crate::solver::SharedPolynomials,
}

impl<const N: usize> crate::solver::RuleBodyLoader<N> for ChartBodies<N> {
    fn load(
        &self,
        rule: usize,
        denominators: &[Arc<crate::algebra::IndexedPolynomial>],
    ) -> Result<Vec<crate::solver::PreparedTerm<N>>, CandidateReductionError> {
        let record = (self.decoded.program.sectors.get(self.ordinal))
            .and_then(|sector| sector.rules.get(rule))
            .ok_or_else(|| invalid("lazy rule body outside its chart"))?;
        let restore = Restore {
            table: &self.decoded.table,
            variables: &self.variables,
            indices: self.context.index_variables(),
        };
        let target = super::bundle_wire::integral::<N>(&record.target).map_err(restore_error)?;
        let terms = restore.rhs(record).map_err(restore_error)?;
        RULE_BODY_LOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.context
            .prepare_rule_body(&target, terms, denominators, Some(&self.interner))
    }
}

/// `len` minus the number of distinct term shifts of `record` (the prepared
/// terms' `duplicate_shifts`, from the records alone).
fn duplicate_shifts(record: &RuleRecord) -> usize {
    let target = &record.target.values;
    let shifts: BTreeSet<Vec<i32>> = (record.rhs.iter())
        .map(|term| {
            (term.integral.values.iter())
                .zip(target)
                .map(|(&child, &target)| i32::from(child) - i32::from(target))
                .collect()
        })
        .collect();
    record.rhs.len() - shifts.len()
}

impl Decoded {
    /// The prepared programs of `chart`, in `context`'s variables; the rules
    /// are restored and prepared one at a time (t162-export); with lazy rule
    /// bodies (batch 12c) only their dispatch parts.
    fn programs<const N: usize>(
        self: &Arc<Self>,
        chart: [bool; N],
        context: Arc<CandidateOwnerContext<N>>,
    ) -> Result<CandidateOwnerPrograms<N>, CandidateReductionError> {
        let program = &self.program;
        let ordinal = (program.sectors.iter())
            .position(|sector| crate::storage_array(&sector.sector, false) == Some(chart))
            .ok_or_else(|| invalid("no chart of this sector"))?;
        let root: [bool; N] =
            crate::storage_array(&program.root_sector, false).ok_or_else(|| invalid("arity"))?;
        let coefficients = context.coefficient_context();
        let variables = storage_variables::<N>(coefficients);
        let indices = *context.index_variables();
        let restore = Restore {
            table: &self.table,
            variables: &variables,
            indices: &indices,
        };
        let profile = payload_profile();
        let (started, rss0) = (
            std::time::Instant::now(),
            if profile { rss_gb() } else { 0.0 },
        );
        let restore_seconds = std::cell::Cell::new(0.0f64);
        let (_, solution, rules) = restore
            .sector_streamed(
                program,
                ordinal,
                &self.ordering,
                coefficients.index_count(),
                None,
                FiniteCasePolicy::SearchFinite,
            )
            .map_err(restore_error)?;
        let input = CandidateOwnerInput {
            sector: chart,
            saved_root: root,
            ordering: self.ordering.clone(),
            solution,
        };
        let terms = program.sectors[ordinal]
            .rules
            .iter()
            .map(|rule| rule.rhs.len())
            .sum::<usize>();
        let lazy = rule_bodies_lazy();
        let prepared = if lazy {
            drop(rules);
            let loader: Arc<dyn crate::solver::RuleBodyLoader<N>> = Arc::new(ChartBodies {
                decoded: Arc::clone(self),
                ordinal,
                context: Arc::clone(&context),
                variables: variables.clone(),
                interner: Default::default(),
            });
            let mut heads = (program.sectors[ordinal].rules.iter().enumerate()).map(
                |(index, record)| -> Result<crate::solver::StreamedRule<N>, CandidateReductionError> {
                    let mut head = restore.rule_head(record, &chart).map_err(restore_error)?;
                    head.dispatch_policy = program.dispatch_policy(ordinal, index);
                    let denominators = restore.rhs_denominators(record).map_err(restore_error)?;
                    Ok(crate::solver::StreamedRule::Lazy(
                        head,
                        crate::solver::LazyRhs {
                            loader: Arc::clone(&loader),
                            index,
                            len: record.rhs.len(),
                            duplicate_shifts: duplicate_shifts(record),
                            denominators,
                        },
                    ))
                },
            );
            let timed = std::iter::from_fn(|| {
                let at = std::time::Instant::now();
                let next = heads.next();
                restore_seconds.set(restore_seconds.get() + at.elapsed().as_secs_f64());
                next
            });
            CandidateOwnerPrograms::try_new_streamed(context, input, timed)
        } else {
            let mut rules = rules;
            let timed = std::iter::from_fn(|| {
                let at = std::time::Instant::now();
                let next = rules.next();
                restore_seconds.set(restore_seconds.get() + at.elapsed().as_secs_f64());
                next
            });
            CandidateOwnerPrograms::try_new_streamed(
                context,
                input,
                timed.map(|rule| rule.map_err(restore_error)),
            )
        };
        if profile {
            let total = started.elapsed().as_secs_f64();
            eprintln!(
                "payload-profile chart {ordinal}: rules {}, rhs terms {terms}, lazy bodies {lazy}, restore (decode coefficients + rule) {:.2} s, \
                 prepare (admit/specialisation programs) {:.2} s, rss {rss0:.2} -> {:.2} GB",
                program.sectors[ordinal].rules.len(),
                restore_seconds.get(),
                total - restore_seconds.get(),
                rss_gb()
            );
        }
        prepared
    }
}

// ----- the rules as data and the canonical dump -----

/// One slot of a payload rule's integral.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CustomPower {
    /// The rule's free index of this slot plus the offset.
    Symbolic(i64),
    /// A fixed power.
    Fixed(i64),
}

/// One generated rule of a payload, as stored: `target = Sum rhs` on the
/// rule's case, coefficients as text (rational functions of `d` and the free
/// indices `n<slot>`, Symbolica's canonical printing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomRule {
    /// The raw chart of the rule (slots of positive power).
    pub chart: u64,
    /// Position of the rule in its chart: the application order.
    pub ordinal: usize,
    /// An affine case (its face plus polynomial equations) or a coordinate face.
    pub affine: bool,
    /// The face: fixed axes and their values, ascending by axis.
    pub fixed: Vec<(usize, i64)>,
    /// The equations of an affine case.
    pub equations: Vec<String>,
    pub target: Vec<CustomPower>,
    pub rhs: Vec<(Vec<CustomPower>, String)>,
    /// Exceptional branches, each a list of polynomial conditions.
    pub exclusions: Vec<Vec<String>>,
    /// Dispatched after the baseline partition (a schema v3 dispatch entry).
    pub dispatched: bool,
    /// Provenance: the seed rows (IBP row x seed) the rule was solved from.
    pub sources: usize,
}

fn custom_powers(record: &IntegralRecord) -> Vec<CustomPower> {
    (record.symbolic.iter().zip(&record.values))
        .map(|(&symbolic, &value)| {
            if symbolic {
                CustomPower::Symbolic(i64::from(value))
            } else {
                CustomPower::Fixed(i64::from(value))
            }
        })
        .collect()
}

/// `(n0+1, 1, n2, 0)`: `n<slot>` is the free index of that slot, the name of
/// its variable in the coefficients (`n0` is slot 0).
fn powers_text(powers: &[CustomPower]) -> String {
    let slots: Vec<String> = (powers.iter().enumerate())
        .map(|(slot, power)| match *power {
            CustomPower::Symbolic(0) => format!("n{slot}"),
            CustomPower::Symbolic(offset) => format!("n{slot}{offset:+}"),
            CustomPower::Fixed(value) => value.to_string(),
        })
        .collect();
    format!("({})", slots.join(", "))
}

impl Decoded {
    fn text(&self, id: u32) -> Result<String, PError> {
        let id = CoefficientId::try_from_index(id as usize).map_err(payload_error)?;
        Ok(self
            .table
            .coefficient(id)
            .map_err(payload_error)?
            .plain_text())
    }
}

/// Every rule of a payload, chart by chart in the payload's order, with its
/// coefficients. The payload is bound to the family it records.
pub fn custom_payload_rules(payload: &[u8]) -> Result<Vec<CustomRule>, PError> {
    let decoded = decode(None, payload)?;
    let program = &decoded.program;
    let texts = |ids: &[u32]| -> Result<Vec<String>, PError> {
        ids.iter().map(|&id| decoded.text(id)).collect()
    };
    let mut rules = Vec::new();
    for (sector_ordinal, sector) in program.sectors.iter().enumerate() {
        for (ordinal, rule) in sector.rules.iter().enumerate() {
            let case = &rule.case;
            let rhs = (rule.rhs.iter())
                .map(|term| {
                    Ok((
                        custom_powers(&term.integral),
                        decoded.text(term.coefficient)?,
                    ))
                })
                .collect::<Result<_, PError>>()?;
            rules.push(CustomRule {
                chart: mask(&sector.sector),
                ordinal,
                affine: case.kind == "affine",
                fixed: (case.fixed_axes.iter().zip(&case.fixed_values))
                    .map(|(&axis, &value)| (axis, i64::from(value)))
                    .collect(),
                equations: texts(&case.equations)?,
                target: custom_powers(&rule.target),
                rhs,
                exclusions: (rule.exclusions.iter())
                    .map(|branch| texts(branch))
                    .collect::<Result<_, _>>()?,
                dispatched: program
                    .rule_dispatch
                    .binary_search_by_key(&(sector_ordinal, ordinal), |entry| {
                        (entry.sector, entry.rule)
                    })
                    .is_ok(),
                sources: rule.sources.len(),
            });
        }
    }
    Ok(rules)
}

/// The decoded coefficient table of a payload and, per rule (chart by chart in
/// the payload's order), the coefficient ids of its RHS terms. Measurement
/// access for coefficient-representation studies (coef-form); no restore.
#[derive(Debug)]
pub struct CustomCoefficientTable {
    pub coefficients: Vec<Coefficient>,
    pub rules: Vec<Vec<u32>>,
    pub symbolic_slots: usize,
}

/// [`CustomCoefficientTable`] of `payload`, bound to the family it records.
pub fn custom_payload_coefficient_table(payload: &[u8]) -> Result<CustomCoefficientTable, PError> {
    let decoded = decode(None, payload)?;
    let mut coefficients = Vec::with_capacity(decoded.table.len());
    for index in 0..decoded.table.len() {
        let id = CoefficientId::try_from_index(index).map_err(payload_error)?;
        coefficients.push(
            decoded
                .table
                .coefficient(id)
                .map_err(payload_error)?
                .as_ref()
                .clone(),
        );
    }
    let rules = (decoded.program.sectors.iter())
        .flat_map(|sector| sector.rules.iter())
        .map(|rule| rule.rhs.iter().map(|term| term.coefficient).collect())
        .collect();
    Ok(CustomCoefficientTable {
        coefficients,
        rules,
        symbolic_slots: decoded.program.root_sector.len(),
    })
}

/// A payload as one canonical text ([`CUSTOM_PAYLOAD_DUMP_VERSION`] first):
/// its structure, every chart with its residuals and every rule with its
/// coefficients. Equal payloads give equal dumps whatever the process symbol
/// table was at generation (the payload bytes embed it), so the dump serves
/// test guards and library comparisons.
pub fn custom_payload_dump(payload: &[u8]) -> Result<String, PError> {
    let summary = inspect_custom_payload(payload)?;
    let rules = custom_payload_rules(payload)?;
    let mut dump = String::new();
    let write = |dump: &mut String, line: fmt::Arguments<'_>| {
        dump.write_fmt(line).expect("writing to a String");
        dump.push('\n');
    };
    write(&mut dump, format_args!("{CUSTOM_PAYLOAD_DUMP_VERSION}"));
    write(&mut dump, format_args!("schema {}", summary.schema));
    write(
        &mut dump,
        format_args!("family {}", summary.family_fingerprint),
    );
    write(
        &mut dump,
        format_args!(
            "arity {}, support {:#x}, two-sided {:#x}",
            summary.arity, summary.support, summary.two_sided_axes
        ),
    );
    write(&mut dump, format_args!("order {}", summary.ordering));
    for chart in &summary.charts {
        write(
            &mut dump,
            format_args!(
                "chart {:#x}: {} rules, residuals {:?}",
                chart.chart, chart.rules, chart.residuals
            ),
        );
    }
    for rule in &rules {
        write(
            &mut dump,
            format_args!(
                "rule {:#x}/{}: {} {:?}{}, target {}",
                rule.chart,
                rule.ordinal,
                if rule.affine { "affine" } else { "coordinate" },
                rule.fixed,
                if rule.dispatched { ", dispatched" } else { "" },
                powers_text(&rule.target)
            ),
        );
        for equation in &rule.equations {
            write(&mut dump, format_args!("  equation {equation}"));
        }
        for (powers, coefficient) in &rule.rhs {
            write(
                &mut dump,
                format_args!("  + ({coefficient}) {}", powers_text(powers)),
            );
        }
        for branch in &rule.exclusions {
            write(&mut dump, format_args!("  exclusion {}", branch.join(", ")));
        }
    }
    Ok(dump)
}

/// The coefficients of a payload, measured (p5l-library session 2: the size
/// of an expanded versus a factored coefficient encoding).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CustomCoefficientStats {
    pub coefficients: usize,
    pub numerator_terms: u64,
    pub denominator_terms: u64,
    pub max_numerator_degree: u64,
    pub max_denominator_degree: u64,
    pub decode_seconds: f64,
    /// The sample: the `sample` coefficients with the most terms, then
    /// `sample` evenly spaced others.
    pub sampled: usize,
    /// Decimal digits of every integer coefficient plus 2 per term (an
    /// exponent), expanded numerator and denominator.
    pub sampled_expanded_digits: u64,
    /// The same over the irreducible factors over Z of numerator and denominator.
    pub sampled_factored_digits: u64,
    pub sampled_expanded_terms: u64,
    pub sampled_factored_terms: u64,
    pub sampled_factors: u64,
    pub factor_seconds: f64,
}

/// [`CustomCoefficientStats`] of `payload`.
pub fn custom_payload_coefficient_stats(
    payload: &[u8],
    sample: usize,
) -> Result<CustomCoefficientStats, PError> {
    use symbolica::poly::factor::Factorize;
    let started = std::time::Instant::now();
    let decoded = decode(None, payload)?;
    let mut stats = CustomCoefficientStats {
        coefficients: decoded.table.len(),
        decode_seconds: started.elapsed().as_secs_f64(),
        ..CustomCoefficientStats::default()
    };
    let coefficient = |index: usize| -> Result<Arc<Coefficient>, PError> {
        let id = CoefficientId::try_from_index(index).map_err(|e| payload_error(e.to_string()))?;
        decoded
            .table
            .coefficient(id)
            .map_err(|e| payload_error(e.to_string()))
    };
    type Poly = symbolica::prelude::MultivariatePolynomial<symbolica::prelude::IntegerRing, u16>;
    let degree = |poly: &Poly| -> u64 {
        (0..poly.nvars())
            .map(|x| u64::from(poly.degree(x)))
            .max()
            .unwrap_or(0)
    };
    let mut sizes = Vec::with_capacity(stats.coefficients);
    for index in 0..stats.coefficients {
        let c = coefficient(index)?;
        stats.numerator_terms += c.numerator.nterms() as u64;
        stats.denominator_terms += c.denominator.nterms() as u64;
        stats.max_numerator_degree = stats.max_numerator_degree.max(degree(&c.numerator));
        stats.max_denominator_degree = stats.max_denominator_degree.max(degree(&c.denominator));
        sizes.push((c.numerator.nterms() + c.denominator.nterms(), index));
    }
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    let mut chosen: BTreeSet<usize> = sizes.iter().take(sample).map(|&(_, i)| i).collect();
    if stats.coefficients > 0 && sample > 0 {
        let stride = (stats.coefficients / sample).max(1);
        chosen.extend((0..stats.coefficients).step_by(stride).take(sample));
    }
    let digits = |poly: &Poly| -> u64 {
        poly.coefficients
            .iter()
            .map(|c| c.to_string().len() as u64 + 2)
            .sum()
    };
    let started = std::time::Instant::now();
    for index in chosen {
        let c = coefficient(index)?;
        stats.sampled += 1;
        for poly in [&c.numerator, &c.denominator] {
            stats.sampled_expanded_digits += digits(poly);
            stats.sampled_expanded_terms += poly.nterms() as u64;
            if poly.nterms() <= 1 {
                stats.sampled_factored_digits += digits(poly);
                stats.sampled_factored_terms += poly.nterms() as u64;
                stats.sampled_factors += 1;
                continue;
            }
            for (factor, _) in poly.factor() {
                stats.sampled_factored_digits += digits(&factor) + 1;
                stats.sampled_factored_terms += factor.nterms() as u64;
                stats.sampled_factors += 1;
            }
        }
    }
    stats.factor_seconds = started.elapsed().as_secs_f64();
    Ok(stats)
}

/// Prepares one chart of a payload on first use. t162-export: the decoded
/// payload (rule records + coefficient table) is released once every chart
/// is prepared; the deferred programs cache each chart's prepared owner (a
/// success is never prepared again), so nothing reads it afterwards.
#[derive(Debug)]
struct PayloadLoader {
    decoded: std::sync::Mutex<Option<Arc<Decoded>>>,
    unprepared: std::sync::Mutex<BTreeSet<Vec<bool>>>,
}

impl PayloadLoader {
    fn new(decoded: Decoded) -> Self {
        let unprepared = (decoded.program.sectors.iter())
            .map(|sector| sector.sector.clone())
            .collect();
        Self {
            decoded: std::sync::Mutex::new(Some(Arc::new(decoded))),
            unprepared: std::sync::Mutex::new(unprepared),
        }
    }
}

impl<const N: usize> DeferredCandidateOwnerLoader<N> for PayloadLoader {
    fn prepare(
        &self,
        sector: [bool; N],
        context: Arc<CandidateOwnerContext<N>>,
    ) -> Result<CandidateOwnerPrograms<N>, CandidateReductionError> {
        let decoded = (self.decoded.lock())
            .map_err(|_| invalid("payload loader lock poisoned"))?
            .clone()
            .ok_or_else(|| invalid("payload released after every chart was prepared"))?;
        let programs = decoded.programs(sector, context)?;
        drop(decoded);
        let mut unprepared =
            (self.unprepared.lock()).map_err(|_| invalid("payload loader lock poisoned"))?;
        unprepared.retain(|chart| crate::storage_array(chart, false) != Some(sector));
        if unprepared.is_empty()
            && let Ok(mut decoded) = self.decoded.lock()
        {
            decoded.take();
        }
        Ok(programs)
    }
}

/// batch 12a: an item dispatched at a table position.
enum Positioned<'a> {
    Alias(&'a super::table_import::SlotAliasRecord),
    Recipe {
        recipes: &'a RecipeDispatch,
        index: usize,
        rules_before: usize,
    },
}

impl Positioned<'_> {
    fn rules_before(&self) -> usize {
        match self {
            Self::Alias(alias) => alias.rules_before,
            Self::Recipe { rules_before, .. } => *rules_before,
        }
    }

    fn table_index(&self) -> usize {
        match self {
            Self::Alias(alias) => alias.index,
            Self::Recipe { recipes, index, .. } => recipes.bundle().records[*index]
                .position
                .as_ref()
                .map_or(usize::MAX, |position| position.index),
        }
    }
}

// ----- the lane step -----

/// A Custom owner's program: the generated rules of every raw chart of its
/// support, prepared chart by chart on first use. `N` is the storage arity of
/// the owner presentation (its slot count without `capacity-dispatch`).
pub struct CustomStep<const N: usize> {
    presentation: PresentationId,
    arity: usize,
    forced: u64,
    support: u64,
    charts: Vec<u64>,
    residuals: BTreeSet<IntegralKey>,
    programs: DeferredCandidateOwnerPrograms<N>,
    /// boxed-node: the box of a boxed table's payload.
    boxed: Option<Arc<BoxedNodeRecord>>,
    /// vk5l WP1: the certified key set of a boxed payload (decoded when the
    /// owner's program is built: on its first use).
    certified: Option<Arc<CertifiedKeySet>>,
    /// vk5l WP2: the recipe records of a boxed payload and their in-process
    /// solve ([`super::recipes`]).
    recipes: Option<Arc<RecipeDispatch>>,
    /// Slot-permuted alias rules of the payload ([`super::table_import::SlotAliasRecord`]): dispatched in table order with the rules (`rules_before`).
    aliases: Vec<super::table_import::SlotAliasRecord>,
}

/// vk5l WP2: what the dispatch of one key gives.
enum KeyApplied {
    Terminal,
    /// Children (owner presentation slots) with their exact coefficients, and
    /// the rule or recipe that gave them.
    Children(BTreeMap<IntegralKey, Coefficient>, KeyVia),
}

#[derive(Clone, Copy, Debug)]
enum KeyVia {
    /// `(chart, position in the chart's rule list)`.
    Rule(u64, usize),
    /// A recipe record.
    Recipe,
    /// A slot-permuted alias rule.
    Alias,
}

impl<const N: usize> fmt::Debug for CustomStep<N> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CustomStep")
            .field("presentation", &self.presentation.0)
            .field("arity", &self.arity)
            .field("support", &format_args!("{:#x}", self.support))
            .field("charts", &self.charts)
            .field("residuals", &self.residuals)
            .field(
                "boxed",
                &self.boxed.as_ref().map(|record| record.describe()),
            )
            .field("certified", &self.certified.as_ref().map(|set| set.len()))
            .field("recipes", &self.recipes)
            .finish_non_exhaustive()
    }
}

impl<const N: usize> CustomStep<N> {
    /// The owner support: the generation root, with every eps axis.
    pub fn support(&self) -> u64 {
        self.support
    }

    /// The raw charts, ascending.
    pub fn charts(&self) -> &[u64] {
        &self.charts
    }

    /// The residual keys: the owner's terminals.
    pub fn residuals(&self) -> &BTreeSet<IntegralKey> {
        &self.residuals
    }

    fn chart(&self, powers: &[i64]) -> [bool; N] {
        std::array::from_fn(|slot| powers.get(slot).copied().unwrap_or(0) > 0)
    }

    /// The box record of a boxed owner.
    pub fn boxed(&self) -> Option<&BoxedNodeRecord> {
        self.boxed.as_deref()
    }

    /// vk5l WP1: the certified key set of a boxed owner.
    pub fn certified(&self) -> Option<&CertifiedKeySet> {
        self.certified.as_deref()
    }

    /// The typed refusal of a key no rule covers: [`PError::OutsideBox`] for a
    /// key outside a boxed owner's box, [`PError::Uncovered`] otherwise (inside
    /// the box it is a defect of a partial table). vk5l WP1: with a certified
    /// set, [`PError::OutsideCertifiedSet`] for a key outside it (inside it,
    /// [`PError::Uncovered`], a defect).
    fn uncovered(&self, class: OwnerClassId, key: IntegralKey) -> PError {
        match (&self.boxed, &self.certified) {
            (Some(record), Some(set)) if !set.contains(key.powers()) => {
                outside_certified(class, key, record, set)
            }
            (Some(record), None) if !record.contains(key.powers()) => PError::OutsideBox {
                class,
                violated: record.violation(key.powers()).map(Box::new),
                key,
                node: record.node.clone(),
                definition: record.describe(),
                request: None,
            },
            _ => PError::Uncovered { class, key },
        }
    }

    /// vk5l WP1: `powers` is in the domain of a boxed owner: its certified
    /// set, else its box (`None`: not boxed).
    fn in_domain(&self, powers: &[i64]) -> Option<bool> {
        match (&self.boxed, &self.certified) {
            (Some(_), Some(set)) => Some(set.contains(powers)),
            (Some(record), None) => Some(record.contains(powers)),
            _ => None,
        }
    }

    fn support_of(&self, powers: &[i64]) -> u64 {
        powers
            .iter()
            .enumerate()
            .filter(|&(_, &power)| power > 0)
            .fold(self.forced, |mask, (slot, _)| mask | 1 << slot)
    }

    /// `powers` is a key of this owner: the presentation's arity, the owner support.
    fn check_key(&self, presentation: PresentationId, powers: &[i64]) -> Result<(), PError> {
        if presentation != self.presentation
            || powers.len() != self.arity
            || self.support_of(powers) != self.support
        {
            return Err(PError::Contract(format!(
                "custom owner on presentation {}, support {:#x}: key {powers:?} of presentation {}",
                self.presentation.0, self.support, presentation.0
            )));
        }
        Ok(())
    }

    fn terminal(&self, cx: &PStepContext<'_>, key: &IntegralKey) -> Result<PTerminalId, PError> {
        let class = cx.owner.spec.class;
        cx.owner
            .spec
            .terminals
            .iter()
            .copied()
            .find(|terminal| {
                matches!(
                    cx.library.terminals().get(terminal.0 as usize),
                    Some(PTerminal::Residual { owner, key: residual }) if *owner == class && residual == key
                )
            })
            .ok_or_else(|| {
                PError::MalformedLibrary(format!(
                    "the residual {:?} of custom owner {:016x} is no terminal of the library",
                    key.powers(),
                    class.0
                ))
            })
    }

    /// Prepare every chart now (otherwise each is prepared on its first step),
    /// through the step itself at the chart's corner (every slot of the chart
    /// at power 1, the others at 0): the rules restore through the solver's
    /// admission, the prepared residuals equal the payload's, and the corner is
    /// a residual or covered by a rule.
    fn prepare_charts(&self) -> Result<(), PError> {
        for &chart in &self.charts {
            let corner: Vec<i64> = (0..self.arity)
                .map(|slot| i64::from(chart >> slot & 1 == 1))
                .collect();
            let failed = |detail: String| {
                PError::MalformedLibrary(format!(
                    "custom owner on presentation {}: chart {chart:#x} at {corner:?}: {detail}",
                    self.presentation.0
                ))
            };
            let integral = IntegralKey::try_new(corner.iter().copied())
                .map_err(|error| failed(error.to_string()))?;
            let applied = apply_prepared_owner(
                &self.programs,
                &self.chart(&corner),
                &integral,
                &mut Vec::new(),
                &mut ReductionRequest::default(),
                &mut ReductionStatistics::default(),
                &ReductionLimits::default(),
            );
            match applied {
                Ok(AppliedOwnerStep::Terminal | AppliedOwnerStep::Applied(..)) => {}
                Ok(AppliedOwnerStep::Uncovered) => return Err(failed("uncovered".to_owned())),
                Err(CandidateReductionError::Application(error)) => {
                    return Err(PError::Engine(error));
                }
                Err(error) => return Err(failed(error.to_string())),
            }
        }
        Ok(())
    }
}

impl<const N: usize> CustomStep<N> {
    /// vk5l WP2: the recipe dispatch of a boxed owner, if it has recipes.
    pub fn recipes(&self) -> Option<&RecipeDispatch> {
        self.recipes.as_deref()
    }

    /// vk5l WP2: the one dispatch of a key, shared by the lane step and the
    /// load-time checks: (recipes first, if the bundle says so) the table's
    /// rules under first match, then the first recipe record whose domain
    /// holds the key (inside the certified set / box); no rule and no record:
    /// the typed refusal of [`Self::uncovered`]. A recipe that fails is
    /// [`PError::RecipeFailed`], never another rule.
    fn apply_key(
        &self,
        class: OwnerClassId,
        powers: &[i64],
        integral: &IntegralKey,
        conditions: &mut Vec<Coefficient>,
        limits: &ReductionLimits,
    ) -> Result<KeyApplied, PError> {
        // vk5l WP2 (manifest): a shipped entry with precedence `over_table`
        // comes before the table's first match
        if let Some(recipes) = &self.recipes
            && let Some((relation, id)) = recipes.entry_over_table(powers)?
        {
            return Ok(KeyApplied::Children(
                relation_children(&relation, &id)?,
                KeyVia::Recipe,
            ));
        }
        if let Some(recipes) = &self.recipes
            && recipes.order() == RecipeDispatchOrder::RecipesFirst
            && !self.residuals.contains(integral)
            && let Some(index) = self.recipe_of(recipes, powers)
        {
            return self.apply_recipe(recipes, index, powers);
        }
        let chart = self.chart(powers);
        let positioned = self.first_positioned(powers);
        let guards = conditions.len();
        let applied = apply_prepared_owner(
            &self.programs,
            &chart,
            integral,
            conditions,
            &mut ReductionRequest::default(),
            &mut ReductionStatistics::default(),
            limits,
        );
        match applied {
            Ok(AppliedOwnerStep::Terminal) => Ok(KeyApplied::Terminal),
            Ok(AppliedOwnerStep::Applied(terms, position)) => match positioned {
                // first match: an alias or positioned recipe before the matched rule in the table wins
                Some(item) if item.rules_before() <= position => {
                    conditions.truncate(guards);
                    self.apply_positioned(item, powers)
                }
                _ => Ok(KeyApplied::Children(
                    terms,
                    KeyVia::Rule(mask(&chart), position),
                )),
            },
            Ok(AppliedOwnerStep::Uncovered) | Err(CandidateReductionError::Uncovered { .. }) => {
                if let Some(item) = positioned {
                    return self.apply_positioned(item, powers);
                }
                match &self.recipes {
                    Some(recipes) if recipes.order() == RecipeDispatchOrder::RulesFirst => {
                        match self.recipe_of(recipes, powers) {
                            Some(index) => self.apply_recipe(recipes, index, powers),
                            // vk5l WP2: no recipe record: a shipped relation
                            // entry or the persistent cache, else the refusal
                            None => match recipes.served_entry(powers)? {
                                Some((relation, id)) => Ok(KeyApplied::Children(
                                    relation_children(&relation, &id)?,
                                    KeyVia::Recipe,
                                )),
                                None => Err(self.uncovered(class, integral.clone())),
                            },
                        }
                    }
                    _ => Err(self.uncovered(class, integral.clone())),
                }
            }
            Err(error) => Err(self.step_error(class, error)),
        }
    }

    /// The first slot-permuted alias rule (in table order) whose domain holds `powers`. It applies when no ordinary
    /// rule of the chart before it in the table matches (`rules_before`).
    fn first_alias(&self, powers: &[i64]) -> Option<&super::table_import::SlotAliasRecord> {
        self.aliases
            .iter()
            .find(|alias| alias.image(powers).is_some())
    }

    /// batch 12a: the first item dispatched at a table position (a slot-permuted alias, a recipe of an unboxed
    /// table) whose domain holds `powers`: the one earliest in the table.
    fn first_positioned(&self, powers: &[i64]) -> Option<Positioned<'_>> {
        let alias = self.first_alias(powers).map(Positioned::Alias);
        let recipe = self.recipes.as_ref().and_then(|recipes| {
            recipes
                .positioned(powers)
                .map(|(index, rules_before)| Positioned::Recipe {
                    recipes,
                    index,
                    rules_before,
                })
        });
        [alias, recipe]
            .into_iter()
            .flatten()
            .min_by_key(|item| (item.rules_before(), item.table_index()))
    }

    fn apply_positioned(&self, item: Positioned<'_>, powers: &[i64]) -> Result<KeyApplied, PError> {
        match item {
            Positioned::Alias(alias) => self.apply_alias(alias, powers),
            Positioned::Recipe { recipes, index, .. } => self.apply_recipe(recipes, index, powers),
        }
    }

    /// `I(key) = c * I(image)` by a slot-permuted alias rule whose domain holds `powers`. The image must stay on the
    /// key's chart and be strictly lower in the owner's order (fail closed otherwise).
    fn apply_alias(
        &self,
        alias: &super::table_import::SlotAliasRecord,
        powers: &[i64],
    ) -> Result<KeyApplied, PError> {
        {
            let image = alias
                .image(powers)
                .expect("the alias's domain holds the key");
            let failed = |detail: String| {
                PError::MalformedLibrary(format!(
                    "custom owner on presentation {}: slot-permuted alias rule {} at {powers:?}: {detail}",
                    self.presentation.0, alias.index
                ))
            };
            if image
                .iter()
                .map(|&p| p > 0)
                .ne(powers.iter().map(|&p| p > 0))
            {
                return Err(failed(format!(
                    "the image {image:?} leaves the key's chart"
                )));
            }
            let ordering = owner_ordering(&self.programs, &self.chart(powers))
                .ok_or_else(|| failed("no chart of the owner holds the key".to_owned()))?;
            let (key_order, image_order) = (
                ordering
                    .complexity_key(powers)
                    .map_err(|error| failed(error.to_string()))?,
                ordering
                    .complexity_key(&image)
                    .map_err(|error| failed(error.to_string()))?,
            );
            if image_order >= key_order {
                return Err(failed(format!(
                    "the image {image:?} is not strictly lower than the key"
                )));
            }
            let child = IntegralKey::try_new(image.iter().copied())
                .map_err(|error| failed(error.to_string()))?;
            let coefficient = self
                .programs
                .context()
                .coefficient_context()
                .base()
                .integer(alias.coefficient);
            Ok(KeyApplied::Children(
                std::collections::BTreeMap::from([(child, coefficient)]),
                KeyVia::Alias,
            ))
        }
    }

    /// vk5l WP2: a key outside the certified set (policy `Solve`): the
    /// table's rules under first match (a rule is an identity on its whole
    /// domain), then [`RecipeDispatch::solve_outside`]; without recipes, the
    /// typed refusal.
    fn apply_outside(
        &self,
        class: OwnerClassId,
        powers: &[i64],
        integral: &IntegralKey,
        conditions: &mut Vec<Coefficient>,
        limits: &ReductionLimits,
    ) -> Result<KeyApplied, PError> {
        // (0) a shipped entry with precedence `over_table` (node manifest)
        if let Some(recipes) = &self.recipes
            && let Some((relation, id)) = recipes.entry_over_table(powers)?
        {
            super::recipes::count_outside_entry_hit();
            return Ok(KeyApplied::Children(
                relation_children(&relation, &id)?,
                KeyVia::Recipe,
            ));
        }
        // (1) the table's first match (parametric, strictly lowering rules),
        // unless the node's settings forbid rules outside the set
        let rules_outside = self
            .boxed
            .as_ref()
            .is_none_or(|record| super::recipes::outside_settings_of(&record.node).rules_outside);
        if rules_outside {
            let chart = self.chart(powers);
            let alias = self.first_alias(powers);
            let guards = conditions.len();
            let applied = apply_prepared_owner(
                &self.programs,
                &chart,
                integral,
                conditions,
                &mut ReductionRequest::default(),
                &mut ReductionStatistics::default(),
                limits,
            );
            match applied {
                Ok(AppliedOwnerStep::Terminal) => return Ok(KeyApplied::Terminal),
                Ok(AppliedOwnerStep::Applied(_, position))
                    if alias.is_some_and(|alias| alias.rules_before <= position) =>
                {
                    conditions.truncate(guards);
                    return self.apply_alias(alias.expect("matched"), powers);
                }
                Ok(AppliedOwnerStep::Applied(terms, position)) => {
                    super::recipes::count_outside_rule_step();
                    return Ok(KeyApplied::Children(
                        terms,
                        KeyVia::Rule(mask(&chart), position),
                    ));
                }
                Ok(AppliedOwnerStep::Uncovered)
                | Err(CandidateReductionError::Uncovered { .. }) => {
                    if let Some(alias) = alias {
                        return self.apply_alias(alias, powers);
                    }
                }
                Err(error) => return Err(self.step_error(class, error)),
            }
        }
        // (2) shipped entries / persistent cache, (3) recipe families,
        // (4) the typed refusal
        match &self.recipes {
            Some(recipes) => match recipes.solve_outside(powers)? {
                Some((relation, id)) => Ok(KeyApplied::Children(
                    relation_children(&relation, &id)?,
                    KeyVia::Recipe,
                )),
                None => Err(self.uncovered(class, integral.clone())),
            },
            None => Err(self.uncovered(class, integral.clone())),
        }
    }

    /// The recipe record of `powers`: inside the owner's domain (certified
    /// set, else box) and a record's domain.
    fn recipe_of(&self, recipes: &RecipeDispatch, powers: &[i64]) -> Option<usize> {
        if self.in_domain(powers) == Some(false) {
            return None;
        }
        recipes.find(powers)
    }

    fn apply_recipe(
        &self,
        recipes: &RecipeDispatch,
        index: usize,
        powers: &[i64],
    ) -> Result<KeyApplied, PError> {
        let (relation, _) = recipes.relation(index, powers)?;
        let children = relation_children(&relation, &recipes.bundle().records[index].id)?;
        Ok(KeyApplied::Children(children, KeyVia::Recipe))
    }

    /// vk5l WP2: one shortest rule chain from `from` to `to` (owner keys)
    /// through this owner's rules and the recipe relations already solved in
    /// this process (no new solve), at most `budget` keys expanded.
    pub fn chain_to(&self, from: &[i64], to: &[i64], budget: usize) -> Option<Vec<PChainLink>> {
        use std::collections::{HashMap, HashSet, VecDeque};
        if self.support_of(from) != self.support {
            return None;
        }
        let mut parent: HashMap<Vec<i64>, (Vec<i64>, String)> = HashMap::new();
        let mut queue = VecDeque::from([from.to_vec()]);
        let mut seen = HashSet::from([from.to_vec()]);
        let mut expanded = 0;
        while let Some(powers) = queue.pop_front() {
            if powers == to {
                let mut chain = vec![];
                let mut at = powers;
                while let Some((up, via)) = parent.get(&at) {
                    chain.push(PChainLink {
                        key: at.clone(),
                        via: via.clone(),
                    });
                    at = up.clone();
                }
                chain.push(PChainLink {
                    key: at,
                    via: "request input".to_owned(),
                });
                chain.reverse();
                return Some(chain);
            }
            expanded += 1;
            if expanded > budget {
                return None;
            }
            let Some(children) = self.apply_known(&powers) else {
                continue;
            };
            for (child, via) in children {
                if self.support_of(&child) == self.support && seen.insert(child.clone()) {
                    parent.insert(child.clone(), (powers.clone(), via));
                    queue.push_back(child);
                }
            }
        }
        None
    }

    /// The children of `powers` by a rule or an already solved recipe
    /// relation, with what gave them (chain search only).
    fn apply_known(&self, powers: &[i64]) -> Option<Vec<(Vec<i64>, String)>> {
        let key = IntegralKey::try_new(powers.iter().copied()).ok()?;
        let chart = self.chart(powers);
        match apply_prepared_owner(
            &self.programs,
            &chart,
            &key,
            &mut Vec::new(),
            &mut ReductionRequest::default(),
            &mut ReductionStatistics::default(),
            &ReductionLimits::default(),
        ) {
            Ok(AppliedOwnerStep::Applied(terms, position)) => {
                let via = format!("table rule {position} (chart {:#x})", mask(&chart));
                Some(
                    terms
                        .into_keys()
                        .map(|child| (child.powers().to_vec(), via.clone()))
                        .collect(),
                )
            }
            Ok(AppliedOwnerStep::Uncovered) | Err(CandidateReductionError::Uncovered { .. }) => {
                let recipes = self.recipes.as_ref()?;
                let index = self.recipe_of(recipes, powers)?;
                let via = format!("recipe {}", recipes.bundle().records[index].id);
                Some(match recipes.known(index, powers) {
                    Some(relation) => relation
                        .children
                        .iter()
                        .map(|(child, _)| (child.clone(), via.clone()))
                        .collect(),
                    None => Vec::new(),
                })
            }
            _ => None,
        }
    }
}

/// Plan M2 sec.3.4: the residuals of an eps owner sit at `n = 1` on every eps
/// axis (`forced`), Forcer's master position `1 + j eps` and the least excess
/// of the two-sided order.
fn check_residual_positions(forced: u64, residuals: &[IntegralKey]) -> Result<(), PError> {
    for residual in residuals {
        let off = (residual.powers().iter().enumerate())
            .any(|(slot, &power)| forced >> slot & 1 == 1 && power != 1);
        if off {
            return Err(PError::Generation(format!(
                "eps custom owner residual {:?} is off n = 1 on the eps axes {forced:#x}",
                residual.powers()
            )));
        }
    }
    Ok(())
}

/// The children of a solved recipe relation as owner keys.
fn relation_children(
    relation: &super::recipes::Relation,
    id: &str,
) -> Result<BTreeMap<IntegralKey, Coefficient>, PError> {
    let mut children = BTreeMap::new();
    for (child, coefficient) in &relation.children {
        let key = IntegralKey::try_new(child.iter().copied())
            .map_err(|error| PError::Contract(error.to_string()))?;
        if children.insert(key, coefficient.clone()).is_some() {
            return Err(PError::MalformedLibrary(format!(
                "recipe {id}: the relation names {child:?} twice"
            )));
        }
    }
    Ok(children)
}

/// vk5l WP1: the refusal of `key`, outside the certified set of a boxed owner.
fn outside_certified(
    class: OwnerClassId,
    key: IntegralKey,
    record: &BoxedNodeRecord,
    set: &CertifiedKeySet,
) -> PError {
    PError::OutsideCertifiedSet {
        class,
        violated: record.violation(key.powers()).map(Box::new),
        key,
        node: record.node.clone(),
        definition: record.describe(),
        certified_keys: set.len() as u64,
        request: None,
    }
}

fn step_error(class: OwnerClassId, error: CandidateReductionError) -> PError {
    match error {
        CandidateReductionError::Application(error) => PError::Engine(error),
        CandidateReductionError::Uncovered { target } => PError::Uncovered { class, key: target },
        other => PError::MalformedLibrary(format!("custom owner {:016x}: {other}", class.0)),
    }
}

impl<const N: usize> CustomStep<N> {
    /// [`step_error`], with a boxed owner's uncovered key outside its box as
    /// [`PError::OutsideBox`].
    fn step_error(&self, class: OwnerClassId, error: CandidateReductionError) -> PError {
        match error {
            CandidateReductionError::Uncovered { target } => self.uncovered(class, target),
            other => step_error(class, other),
        }
    }
}

impl<const N: usize> PLaneStep for CustomStep<N> {
    fn lane(&self) -> OwnerLane {
        OwnerLane::Custom
    }

    /// One rule application, evaluated under the request's limits
    /// (`cx.limits`, M3-I1; with `ReductionLimits::default()` exactly as
    /// before). Preparing a chart on its first step still runs under the
    /// owner context's build-time `ReductionLimits::default()`, so a prepared
    /// chart does not depend on which request prepared it.
    fn step(&self, cx: &PStepContext<'_>, key: &PKeyView<'_>) -> Result<PStepOut, PError> {
        self.check_key(key.presentation, key.powers)?;
        let class = cx.owner.spec.class;
        let integral = IntegralKey::try_new(key.powers.iter().copied())
            .map_err(|error| PError::Contract(error.to_string()))?;
        // vk5l WP1 (decision Q1): the certified set is authoritative. vk5l WP2
        // (user ruling 2026-11-14): a key outside it is solved at run time
        // (rules, then the recipe families at the key, capped) unless the
        // node's policy refuses it.
        let mut conditions = Vec::new();
        let applied = match (&self.boxed, &self.certified) {
            (Some(record), Some(set)) if !set.contains(key.powers) => {
                if outside_policy_of(&record.node) == POutsidePolicy::Refuse {
                    return Err(outside_certified(class, integral, record, set));
                }
                self.apply_outside(class, key.powers, &integral, &mut conditions, cx.limits)?
            }
            _ => self.apply_key(class, key.powers, &integral, &mut conditions, cx.limits)?,
        };
        let mut out = PStepOut {
            conditions,
            ..PStepOut::default()
        };
        match applied {
            KeyApplied::Terminal => {
                let terminal = self.terminal(cx, &integral)?;
                let one = cx.library.coefficient_context().one();
                out.terminals.push((terminal, key.tag.clone(), one));
            }
            KeyApplied::Children(terms, via) => {
                if let KeyVia::Rule(chart, position) = via {
                    record_rule_hit(chart, position);
                }
                for (child, coefficient) in terms {
                    let powers = child.powers();
                    if powers.len() != self.arity {
                        return Err(PError::MalformedLibrary(format!(
                            "custom owner {:016x}: a child {powers:?} of another arity",
                            class.0
                        )));
                    }
                    let stage = if self.support_of(powers) == self.support {
                        PStage::Apply
                    } else {
                        PStage::Route
                    };
                    out.children.push(PChild {
                        stage,
                        presentation: self.presentation,
                        powers: powers.to_vec(),
                        tag: key.tag.clone(),
                        coefficient,
                    });
                }
            }
        }
        Ok(out)
    }

    /// The order the rules were generated in: the runtime descent order of
    /// their own descent checks (two-sided axes ordered by the injective `e(n)`).
    fn order_key(&self, cx: &PStepContext<'_>, powers: &[i64]) -> Result<POrderKey, PError> {
        self.check_key(cx.owner.spec.presentation, powers)?;
        let ordering = owner_ordering(&self.programs, &self.chart(powers)).ok_or_else(|| {
            PError::Contract(format!("no chart of the custom owner holds {powers:?}"))
        })?;
        let key = ordering
            .complexity_key(powers)
            .map_err(|error| PError::Contract(format!("custom owner order: {error}")))?;
        Ok(POrderKey::Complexity(key))
    }

    fn boxed_node(&self) -> Option<&str> {
        self.boxed.as_deref().map(|record| record.node.as_str())
    }

    fn box_contains(&self, powers: &[i64]) -> Option<bool> {
        self.in_domain(powers)
    }

    fn boxed_record(&self) -> Option<Arc<BoxedNodeRecord>> {
        self.boxed.clone()
    }

    fn certified_keys(&self) -> Option<u64> {
        self.certified.as_deref().map(|set| set.len() as u64)
    }

    fn certified_contains(&self, powers: &[i64]) -> Option<bool> {
        self.in_domain(powers)
    }

    fn recipe_chain(&self, from: &[i64], to: &[i64], budget: usize) -> Option<Vec<PChainLink>> {
        self.chain_to(from, to, budget)
    }
}

thread_local! {
    /// The rule the last Custom step of this thread applied, `(chart, position
    /// in the chart's rule list)`: the p path census reads and clears it right
    /// after the step, on the same thread (M5 artefact v2, spec item 8).
    static LAST_RULE: std::cell::Cell<Option<(u64, u32)>> = const { std::cell::Cell::new(None) };
}

fn record_rule_hit(chart: u64, position: usize) {
    let position = u32::try_from(position).unwrap_or(u32::MAX);
    LAST_RULE.with(|cell| cell.set(Some((chart, position))));
}

/// The rule the last Custom step of this thread applied, cleared: `(chart,
/// position in the chart's rule list)`. `None` after any other step.
pub(crate) fn take_rule_hit() -> Option<(u64, u32)> {
    LAST_RULE.with(std::cell::Cell::take)
}

type ZeroCertificateEntry = (
    Arc<crate::family::IntegralFamily>,
    Arc<Vec<zero::Certificate>>,
);

/// The process-wide cache of [`cached_zero_certificates`].
#[allow(clippy::type_complexity)]
static ZERO_CERTIFICATES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<(usize, u64), ZeroCertificateEntry>>,
> = std::sync::OnceLock::new();

/// helper-vh2 B3: entries and certificates of the zero-proof cache.
pub(crate) fn zero_certificate_cache() -> (usize, usize) {
    ZERO_CERTIFICATES.get().map_or((0, 0), |cache| {
        let cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        (
            cache.len(),
            cache.values().map(|(_, proofs)| proofs.len()).sum(),
        )
    })
}

/// helper-vh2 B3: drop the zero-proof cache (rebuilt on use; values never
/// depend on it). Returns the entries dropped.
pub(crate) fn release_zero_certificate_cache() -> usize {
    ZERO_CERTIFICATES.get().map_or(0, |cache| {
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        let entries = cache.len();
        *cache = std::collections::HashMap::new();
        entries
    })
}

/// [`zero_certificates`], computed once per process for each family and
/// support (p5l-library-3): a lazily loaded Custom program evicted under its
/// library's program budget is rebuilt on its next use, and the zero analysis
/// (exact Symanzik determinants per subsector) was most of a 5L rebuild. The
/// proofs depend only on the family and the support; an entry keeps its
/// family alive, so the address key is never reused by another family.
fn cached_zero_certificates(
    presentation: &Presentation,
    support: u64,
) -> Result<Vec<zero::Certificate>, PError> {
    let cache = ZERO_CERTIFICATES.get_or_init(Default::default);
    let key = (Arc::as_ptr(&presentation.family) as usize, support);
    if let Some((_, proofs)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(proofs.as_ref().clone());
    }
    let proofs = Arc::new(zero_certificates(presentation, support)?);
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key)
        .or_insert_with(|| (Arc::clone(&presentation.family), Arc::clone(&proofs)));
    Ok(proofs.as_ref().clone())
}

/// Run `f` with this thread's zero analyzer of `family` (engine threading, batch 10): one analyzer
/// per (thread, family), built on first use and kept (its Symanzik polynomials on this thread's
/// polynomial context), so the many owners of one family and later requests reuse it instead of
/// rebuilding it per owner and per pool thread. An entry holds its family alive (its address cannot
/// be reused by another family); the map is cleared beyond 64 families.
fn with_family_analyzer<R>(
    family: &Arc<crate::family::IntegralFamily>,
    f: impl FnOnce(&zero::Analyzer) -> Result<R, PError>,
) -> Result<R, PError> {
    type Entry = (
        Arc<crate::family::IntegralFamily>,
        std::rc::Rc<zero::Analyzer>,
    );
    thread_local! {
        static ANALYZERS: std::cell::RefCell<std::collections::HashMap<usize, Entry>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
    }
    let key = Arc::as_ptr(family) as usize;
    let cached = ANALYZERS.with_borrow(|map| map.get(&key).map(|(_, analyzer)| analyzer.clone()));
    let analyzer = match cached {
        Some(analyzer) => analyzer,
        None => {
            let analyzer =
                std::rc::Rc::new(zero::Analyzer::try_unrestricted(family).map_err(|error| {
                    PError::Unsupported(format!("custom owner zero analysis: {error}"))
                })?);
            ANALYZERS.with_borrow_mut(|map| {
                if map.len() >= 64 {
                    map.clear();
                }
                map.insert(key, (Arc::clone(family), analyzer.clone()));
            });
            analyzer
        }
    };
    f(&analyzer)
}

/// Zero proofs of the downset of `support` (raw sectors; eps axes are always
/// effective in the analyzer).
///
/// SEQUENTIAL on the calling thread. This runs while an owner program's `OnceLock` is being initialised
/// (`POwner::program` -> `lane_program` -> `build_custom_step_with`): a `par_iter` on the request's rayon pool
/// here let the waiting thread steal another step that waits on the same `OnceLock` (deadlock, batch-10 gate,
/// p_path_census P4L_J11 at 4 / 16 threads). The analyzer comes from this thread's per-family cache
/// ([`with_family_analyzer`]), so a family's Symanzik polynomials are built once per thread, not per owner.
fn zero_certificates(
    presentation: &Presentation,
    support: u64,
) -> Result<Vec<zero::Certificate>, PError> {
    let family = &presentation.family;
    let arity = presentation.slots.len();
    let decide =
        |analyzer: &zero::Analyzer, subset: u64| -> Result<Option<zero::Certificate>, PError> {
            let sector = Mask::try_new(bits(subset, arity))
                .map_err(|error| PError::Contract(error.to_string()))?;
            match analyzer.analyze(&sector).map_err(|error| {
                PError::Unsupported(format!("custom owner zero analysis: {error}"))
            })? {
                zero::Decision::ProvedZero(proof) => Ok(Some(proof)),
                zero::Decision::Inconclusive(_) => Ok(None),
                zero::Decision::Excluded(_) => Err(PError::Unsupported(format!(
                    "custom owner zero analysis excluded the sector {subset:#x}"
                ))),
            }
        };
    with_family_analyzer(family, |analyzer| {
        let mut proofs = Vec::new();
        let mut subset = support;
        loop {
            proofs.extend(decide(analyzer, subset)?);
            if subset == 0 {
                break;
            }
            subset = (subset - 1) & support;
        }
        Ok(proofs)
    })
}

/// The explicit application order of a Custom owner's rules (p artefact v2,
/// notes/artifact-ordering.SPEC.md item 1): per chart (raw sector mask), the
/// payload's rule indices in the order the owner's FirstValid dispatch tries
/// them. Every chart of the payload must be listed, each with a permutation of
/// its rules; anything else is refused. Two rules with the same case are two
/// entries (rules are never keyed by case).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PRuleOrder {
    pub charts: BTreeMap<u64, Vec<u32>>,
}

/// Put the rules of every chart of `program` in the order `order` gives, and
/// move the whole-piece dispatch entries with their rules.
fn apply_rule_order(program: &mut ProgramRecord, order: &PRuleOrder) -> Result<(), PError> {
    let held: BTreeSet<u64> = program.sectors.iter().map(|s| mask(&s.sector)).collect();
    let listed: BTreeSet<u64> = order.charts.keys().copied().collect();
    if held != listed {
        return Err(PError::MalformedLibrary(format!(
            "rule order: charts {listed:x?}, the payload has {held:x?}"
        )));
    }
    let mut moved = Vec::with_capacity(program.rule_dispatch.len());
    for (sector_index, sector) in program.sectors.iter_mut().enumerate() {
        let chart = mask(&sector.sector);
        let permutation = &order.charts[&chart];
        let count = sector.rules.len();
        let mut seen = vec![false; count];
        for &index in permutation {
            match seen.get_mut(index as usize) {
                Some(slot) if !*slot => *slot = true,
                _ => {
                    return Err(PError::MalformedLibrary(format!(
                        "rule order of chart {chart:#x}: {permutation:?} is no permutation of {count} rules"
                    )));
                }
            }
        }
        if permutation.len() != count {
            return Err(PError::MalformedLibrary(format!(
                "rule order of chart {chart:#x}: {} entries for {count} rules",
                permutation.len()
            )));
        }
        let mut position_of = vec![0_usize; count];
        for (position, &index) in permutation.iter().enumerate() {
            position_of[index as usize] = position;
        }
        let rules = std::mem::take(&mut sector.rules);
        let mut slots: Vec<Option<RuleRecord>> = rules.into_iter().map(Some).collect();
        sector.rules = permutation
            .iter()
            .map(|&index| slots[index as usize].take().expect("a permutation"))
            .collect();
        for entry in program
            .rule_dispatch
            .iter()
            .filter(|entry| entry.sector == sector_index)
        {
            let mut entry = entry.clone();
            entry.rule = *position_of.get(entry.rule).ok_or_else(|| {
                payload_error(format!("a dispatch entry names rule {}", entry.rule))
            })?;
            moved.push(entry);
        }
    }
    if moved.len() != program.rule_dispatch.len() {
        return Err(payload_error("a dispatch entry names an unknown chart"));
    }
    moved.sort_by_key(|entry| (entry.sector, entry.rule));
    program.rule_dispatch = moved;
    Ok(())
}

fn build<const N: usize>(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
    prepare: bool,
    order: Option<&PRuleOrder>,
) -> Result<CustomStep<N>, PError> {
    let mut decoded = decode(Some(presentation), payload)?;
    if let Some(order) = order {
        apply_rule_order(&mut decoded.program, order)?;
    }
    let program = &decoded.program;
    let arity = presentation.slots.len();
    let support = mask(&program.root_sector);
    let forced = presentation.forced_axes();
    let two_sided_axes = decoded
        .ordering
        .program()
        .map_or(0, |order| mask(order.two_sided()));
    if forced != 0 && two_sided_axes == 0 {
        return Err(PError::Unsupported(
            "eps custom owner requires two-sided axes".to_owned(),
        ));
    }
    let mut charts: Vec<u64> = program
        .sectors
        .iter()
        .map(|sector| mask(&sector.sector))
        .collect();
    charts.sort_unstable();
    let residuals: Vec<IntegralKey> = (program.sectors.iter())
        .flat_map(|sector| &sector.finite_residuals)
        .map(|residual| IntegralKey::try_new(residual.values.iter().map(|&v| i64::from(v))))
        .collect::<Result<_, _>>()
        .map_err(payload_error)?;
    let described = u32::try_from(residuals.len()).is_ok_and(|count| count == meta.residuals)
        && two_sided_axes == meta.two_sided_axes
        && charts == meta.charts
        && support
            == meta
                .charts
                .iter()
                .fold(forced, |support, chart| support | chart);
    if !described {
        return Err(PError::MalformedLibrary(format!(
            "custom payload and meta disagree: payload support {support:#x}, charts {charts:x?}, \
             two-sided {two_sided_axes:#x}, {} residuals; meta {meta:?}",
            residuals.len()
        )));
    }
    check_residual_positions(forced, &residuals)?;
    // helper-vh2 B3: a provenance line this reader does not understand is a typed refusal, never skipped.
    super::table_import::check_provenance_kinds(&program.family_source)?;
    let boxed = super::table_import::boxed_node_of_source(&program.family_source)?;
    let aliases = super::table_import::slot_aliases_of_source(&program.family_source)?;
    // vk5l WP1: the certified set of a boxed payload, with its record.
    let certified = match &boxed {
        Some(record) => {
            let set = super::table_import::certified_keys_of_source(&program.family_source)?;
            match (&record.certified, &set) {
                (None, None) => {}
                (Some(summary), Some(set))
                    if summary.keys == set.len() as u64
                        && set.arity() == arity
                        && set.frame() == "presentation" => {}
                _ => {
                    return Err(payload_error(format!(
                        "boxed node {}: the record's certified key set does not describe the payload's",
                        record.node
                    )));
                }
            }
            set.map(Arc::new)
        }
        None => None,
    };
    if let Some(record) = &boxed {
        let held: BTreeSet<Vec<i64>> = residuals.iter().map(|key| key.powers().to_vec()).collect();
        let declared: BTreeSet<Vec<i64>> = record.terminals.iter().cloned().collect();
        if held != declared || record.chart.len() != arity || program.sectors.len() != 1 {
            return Err(payload_error(format!(
                "boxed node {}: the record's terminals or chart do not describe the payload",
                record.node
            )));
        }
    }
    // vk5l WP2: the recipe bundle of a boxed payload.
    let recipes = match super::recipes::recipes_of_source(&program.family_source)? {
        Some(bundle) => {
            // batch 12a: an unboxed payload carries recipes only at table positions
            let positioned_only = !bundle.records.is_empty()
                && bundle
                    .records
                    .iter()
                    .all(|record| record.position.is_some());
            if boxed.is_none() && !positioned_only {
                return Err(payload_error(format!(
                    "recipes of node {} on a payload without a box record",
                    bundle.node
                )));
            }
            if let Some(record) = &boxed
                && bundle.node != record.node
            {
                return Err(payload_error(format!(
                    "the recipes of node {} on boxed node {}",
                    bundle.node, record.node
                )));
            }
            let lines = u16::try_from(support.count_ones()).unwrap_or(u16::MAX);
            Some(Arc::new(RecipeDispatch::new(
                bundle,
                arity,
                presentation.family.fingerprint(),
                presentation.family.coefficient_context(),
                lines,
            )?))
        }
        None => None,
    };
    let proofs = cached_zero_certificates(presentation, support)?;
    let scope = CandidateOwnerScope {
        max_numerator_rank: None,
        finite_case_policy: FiniteCasePolicy::SearchFinite,
    };
    let candidate =
        |error: CandidateReductionError| PError::Unsupported(format!("custom owner: {error}"));
    let context = Arc::new(
        CandidateOwnerContext::<N>::try_new_p(
            Arc::clone(&presentation.family),
            scope,
            proofs,
            ReductionLimits::default(),
        )
        .map_err(candidate)?,
    );
    let root: [bool; N] = crate::storage_array(&program.root_sector, false)
        .ok_or_else(|| payload_error("root arity"))?;
    let mut by_chart: BTreeMap<u64, BTreeSet<IntegralKey>> = charts
        .iter()
        .map(|&chart| (chart, BTreeSet::new()))
        .collect();
    for residual in &residuals {
        let chart = mask(
            &residual
                .powers()
                .iter()
                .map(|&power| power > 0)
                .collect::<Vec<_>>(),
        );
        by_chart
            .get_mut(&chart)
            .ok_or_else(|| payload_error("a residual on no chart"))?
            .insert(residual.clone());
    }
    let descriptors = by_chart.into_iter().map(|(chart, terminals)| {
        let sector: [bool; N] = std::array::from_fn(|slot| slot < arity && chart >> slot & 1 == 1);
        DeferredCandidateOwnerDescriptor {
            sector,
            saved_root: root,
            ordering: decoded.ordering.clone(),
            terminals,
        }
    });
    let descriptors: Vec<_> = descriptors.collect();
    let programs = DeferredCandidateOwnerPrograms::try_new(
        context,
        descriptors,
        Arc::new(PayloadLoader::new(decoded)),
    )
    .map_err(candidate)?;
    let step = CustomStep::<N> {
        presentation: presentation.id,
        arity,
        forced,
        support,
        charts,
        residuals: residuals.into_iter().collect(),
        programs,
        boxed: boxed.map(Arc::new),
        certified,
        recipes,
        aliases,
    };
    if prepare {
        step.prepare_charts()?;
    }
    Ok(step)
}

/// The lane step of a Custom owner of `presentation` from its payload and
/// record; each chart is prepared on its first step. Fails closed: an arity
/// outside the compiled runtime registry is [`PError::Unsupported`] (build with
/// `RUSTRED_RUNTIME_ARITIES`); the guard of [`check_custom_owner`]; residuals
/// of an eps owner off `n = 1`; a payload of another family, schema or order,
/// or one that the record does not describe, is refused.
pub fn build_custom_step(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
) -> Result<Arc<dyn PLaneStep>, PError> {
    build_custom_step_with(presentation, payload, meta, false, None)
}

/// [`build_custom_step`] whose FirstValid dispatch tries every chart's rules
/// in the explicit order `order` (p artefact v2) instead of the payload's.
pub fn build_custom_step_ordered(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
    order: Option<&PRuleOrder>,
) -> Result<Arc<dyn PLaneStep>, PError> {
    build_custom_step_with(presentation, payload, meta, false, order)
}

/// [`build_custom_step`] with every chart prepared now: a rule that does not
/// restore through the solver's admission fails here, not at its first step
/// ([`PError::MalformedLibrary`]). Generation builds this way.
pub fn build_custom_step_prepared(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
) -> Result<Arc<dyn PLaneStep>, PError> {
    build_custom_step_with(presentation, payload, meta, true, None)
}

fn build_custom_step_with(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
    prepare: bool,
    order: Option<&PRuleOrder>,
) -> Result<Arc<dyn PLaneStep>, PError> {
    let arity = presentation.slots.len();
    if !crate::compiled_runtime_arities().contains(&arity) {
        return Err(PError::Unsupported(format!(
            "custom owner arity {arity} is not compiled into this RustRed (registered: {:?}); \
             rebuild with RUSTRED_RUNTIME_ARITIES including {arity} (feature runtime-arity-selection)",
            crate::compiled_runtime_arities()
        )));
    }
    check_custom_owner(presentation, meta)?;
    macro_rules! dispatch {
        ($($n:literal),*) => {
            match crate::campaign_storage_arity(arity) {
                $($n => build::<$n>(presentation, payload, meta, prepare, order)
                    .map(|step| Arc::new(step) as Arc<dyn PLaneStep>),)*
                storage => Err(PError::Unsupported(format!(
                    "custom owner arity {arity} has no compiled storage (width {storage}); \
                     rebuild with RUSTRED_RUNTIME_ARITIES including {arity}"
                ))),
            }
        };
    }
    with_candidate_runtime_arities!(dispatch)
}

/// What one rule application of a Custom fallback program does to a key
/// (M5 no6): the key is the program's residual, or the rule's children with the
/// nonzero conditions the step met.
#[derive(Debug)]
pub enum PFallbackApplied {
    Residual,
    Children {
        children: Vec<(Vec<i64>, Coefficient)>,
        conditions: Vec<Coefficient>,
    },
}

/// A Custom owner's program used as the FALLBACK of another owner of the same
/// node (M5 no6: the Scheme owner of no6 closes the keys its Forcer rules do
/// not take with the shipped Custom rules). The program is bound to
/// `presentation` (the presentation the payload was generated on, or one with
/// the same family and slots); it never names terminals: the residual is
/// reported as [`PFallbackApplied::Residual`] and the calling owner maps it.
pub trait PCustomFallback: Send + Sync + fmt::Debug {
    /// The owner support of the payload (its generation root).
    fn support(&self) -> u64;
    /// The payload's residual keys.
    fn residual_keys(&self) -> Vec<IntegralKey>;
    /// One rule application at `powers` (a key of the support).
    fn apply(
        &self,
        class: OwnerClassId,
        powers: &[i64],
        limits: &ReductionLimits,
    ) -> Result<PFallbackApplied, PError>;
    /// The order the rules were generated in (as [`PLaneStep::order_key`]).
    fn order(&self, powers: &[i64]) -> Result<POrderKey, PError>;
}

impl<const N: usize> PCustomFallback for CustomStep<N> {
    fn support(&self) -> u64 {
        self.support
    }

    fn residual_keys(&self) -> Vec<IntegralKey> {
        self.residuals.iter().cloned().collect()
    }

    fn apply(
        &self,
        class: OwnerClassId,
        powers: &[i64],
        limits: &ReductionLimits,
    ) -> Result<PFallbackApplied, PError> {
        self.check_key(self.presentation, powers)?;
        let integral = IntegralKey::try_new(powers.iter().copied())
            .map_err(|error| PError::Contract(error.to_string()))?;
        let mut conditions = Vec::new();
        let applied = apply_prepared_owner(
            &self.programs,
            &self.chart(powers),
            &integral,
            &mut conditions,
            &mut ReductionRequest::default(),
            &mut ReductionStatistics::default(),
            limits,
        )
        .map_err(|error| self.step_error(class, error))?;
        match applied {
            AppliedOwnerStep::Terminal => Ok(PFallbackApplied::Residual),
            AppliedOwnerStep::Uncovered => Err(self.uncovered(class, integral)),
            AppliedOwnerStep::Applied(terms, _) => {
                let mut children = Vec::with_capacity(terms.len());
                for (child, coefficient) in terms {
                    if child.powers().len() != self.arity {
                        return Err(PError::MalformedLibrary(format!(
                            "custom fallback of {:016x}: a child {:?} of another arity",
                            class.0,
                            child.powers()
                        )));
                    }
                    children.push((child.powers().to_vec(), coefficient));
                }
                Ok(PFallbackApplied::Children {
                    children,
                    conditions,
                })
            }
        }
    }

    fn order(&self, powers: &[i64]) -> Result<POrderKey, PError> {
        self.check_key(self.presentation, powers)?;
        let ordering = owner_ordering(&self.programs, &self.chart(powers)).ok_or_else(|| {
            PError::Contract(format!("no chart of the custom fallback holds {powers:?}"))
        })?;
        let key = ordering
            .complexity_key(powers)
            .map_err(|error| PError::Contract(format!("custom fallback order: {error}")))?;
        Ok(POrderKey::Complexity(key))
    }
}

/// The Custom program of `payload` as a fallback ([`PCustomFallback`]) on
/// `presentation`, with the explicit rule order `order` if given: the same
/// checks as [`build_custom_step_ordered`] (guard, arity registry, payload
/// bound to the presentation's family and described by `meta`).
pub fn build_custom_fallback(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
    order: Option<&PRuleOrder>,
) -> Result<Arc<dyn PCustomFallback>, PError> {
    let arity = presentation.slots.len();
    if !crate::compiled_runtime_arities().contains(&arity) {
        return Err(PError::Unsupported(format!(
            "custom fallback arity {arity} is not compiled into this RustRed (registered: {:?})",
            crate::compiled_runtime_arities()
        )));
    }
    check_custom_owner(presentation, meta)?;
    macro_rules! dispatch {
        ($($n:literal),*) => {
            match crate::campaign_storage_arity(arity) {
                $($n => build::<$n>(presentation, payload, meta, false, order)
                    .map(|step| Arc::new(step) as Arc<dyn PCustomFallback>),)*
                storage => Err(PError::Unsupported(format!(
                    "custom fallback arity {arity} has no compiled storage (width {storage})"
                ))),
            }
        };
    }
    with_candidate_runtime_arities!(dispatch)
}

// ----- import-time verification and replay (p5l-converter) -----

/// One rule application of a Custom owner, without a library around it.
enum Applied {
    Terminal,
    Children(Vec<(Vec<i64>, Coefficient)>),
}

/// The owner program of one payload, for checks outside a library.
trait CustomOwnerOps: Sync {
    fn support(&self) -> u64;
    fn arity(&self) -> usize;
    fn forced(&self) -> u64;
    fn is_residual(&self, powers: &[i64]) -> bool;
    fn apply_powers(&self, powers: &[i64]) -> Result<Applied, PError>;
    fn order_of(&self, powers: &[i64]) -> Result<crate::sector::ComplexityKey, PError>;
    fn box_contains(&self, powers: &[i64]) -> Option<bool>;
    /// A boxed owner whose box is not closed (a partial table).
    fn box_partial(&self) -> bool;
    /// The box record of a boxed owner.
    fn box_record(&self) -> Option<&BoxedNodeRecord>;
    /// vk5l WP1: the certified key set of a boxed owner.
    fn certified_set(&self) -> Option<&CertifiedKeySet>;
    /// vk5l WP2: the recipe dispatch of a boxed owner.
    fn recipe_dispatch(&self) -> Option<&RecipeDispatch>;
    /// vk5l WP2: whether the table's rules (or a terminal) take `powers`.
    fn rules_take(&self, powers: &[i64]) -> bool;
}

/// One chunk of the threaded certified-key check: (chunk index, checked keys or (key index, error)).
type ChunkCheck = (usize, Result<usize, (usize, PError)>);

impl<const N: usize> CustomOwnerOps for CustomStep<N> {
    fn support(&self) -> u64 {
        self.support
    }

    fn arity(&self) -> usize {
        self.arity
    }

    fn forced(&self) -> u64 {
        self.forced
    }

    fn is_residual(&self, powers: &[i64]) -> bool {
        IntegralKey::try_new(powers.iter().copied()).is_ok_and(|key| self.residuals.contains(&key))
    }

    /// The step of [`PLaneStep::step`] on `powers`, which must be a key of
    /// the owner support.
    fn apply_powers(&self, powers: &[i64]) -> Result<Applied, PError> {
        if powers.len() != self.arity || self.support_of(powers) != self.support {
            return Err(PError::Contract(format!(
                "custom owner support {:#x}: key {powers:?}",
                self.support
            )));
        }
        let integral = IntegralKey::try_new(powers.iter().copied())
            .map_err(|error| PError::Contract(error.to_string()))?;
        let applied = self.apply_key(
            OwnerClassId(0),
            powers,
            &integral,
            &mut Vec::new(),
            &ReductionLimits::default(),
        )?;
        match applied {
            KeyApplied::Terminal => Ok(Applied::Terminal),
            KeyApplied::Children(terms, _) => Ok(Applied::Children(
                terms
                    .into_iter()
                    .map(|(child, coefficient)| (child.powers().to_vec(), coefficient))
                    .collect(),
            )),
        }
    }

    fn order_of(&self, powers: &[i64]) -> Result<crate::sector::ComplexityKey, PError> {
        let ordering = owner_ordering(&self.programs, &self.chart(powers)).ok_or_else(|| {
            PError::Contract(format!("no chart of the custom owner holds {powers:?}"))
        })?;
        ordering
            .complexity_key(powers)
            .map_err(|error| PError::Contract(format!("custom owner order: {error}")))
    }

    fn box_contains(&self, powers: &[i64]) -> Option<bool> {
        self.in_domain(powers)
    }

    fn box_partial(&self) -> bool {
        self.boxed.as_ref().is_some_and(|record| !record.complete)
    }

    fn box_record(&self) -> Option<&BoxedNodeRecord> {
        self.boxed.as_deref()
    }

    fn certified_set(&self) -> Option<&CertifiedKeySet> {
        self.certified.as_deref()
    }

    fn recipe_dispatch(&self) -> Option<&RecipeDispatch> {
        self.recipes.as_deref()
    }

    fn rules_take(&self, powers: &[i64]) -> bool {
        let Ok(key) = IntegralKey::try_new(powers.iter().copied()) else {
            return false;
        };
        matches!(
            apply_prepared_owner(
                &self.programs,
                &self.chart(powers),
                &key,
                &mut Vec::new(),
                &mut ReductionRequest::default(),
                &mut ReductionStatistics::default(),
                &ReductionLimits::default(),
            ),
            Ok(AppliedOwnerStep::Terminal | AppliedOwnerStep::Applied(..))
        )
    }
}

/// vk5l WP2: one recipe key of a payload ([`custom_payload_recipe_keys`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecipeTarget {
    /// The key, presentation slots and table (recipe) slots.
    pub key: Vec<i64>,
    pub key_table: Vec<i64>,
    pub record: usize,
    pub recipe_id: String,
}

/// vk5l WP2: the keys a payload's dispatch sends to a recipe, in order: the
/// explicit keys of its records, and for predicate records every certified
/// key the predicate holds (under the bundle's dispatch order: a key the
/// rules take first is no recipe key). Empty without recipes.
pub fn custom_payload_recipe_keys(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
) -> Result<Vec<RecipeTarget>, PError> {
    let ops = custom_owner_ops(presentation, payload, meta)?;
    recipe_targets(&*ops)
}

fn recipe_targets(ops: &dyn CustomOwnerOps) -> Result<Vec<RecipeTarget>, PError> {
    let Some(recipes) = ops.recipe_dispatch() else {
        return Ok(Vec::new());
    };
    let rules_first = recipes.order() == RecipeDispatchOrder::RulesFirst;
    let target = |key: Vec<i64>, record: usize| RecipeTarget {
        key_table: recipes.bundle().to_table(&key),
        recipe_id: recipes.bundle().records[record].id.clone(),
        key,
        record,
    };
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for (key, record) in recipes.explicit_keys() {
        if ops.box_contains(&key) == Some(false) || (rules_first && ops.rules_take(&key)) {
            continue;
        }
        seen.insert(key.clone());
        out.push(target(key, record));
    }
    if recipes
        .bundle()
        .records
        .iter()
        .any(|record| record.domain == super::recipes::RecipeDomain::Predicate)
    {
        let keys: Vec<Vec<i64>> = match ops.certified_set() {
            Some(set) => set.keys().collect(),
            None => match ops.box_record() {
                Some(record) => record
                    .definition
                    .keys(&record.chart, super::table_import::MAX_BOX_KEYS)
                    .map_err(PError::MalformedLibrary)?,
                None => Vec::new(),
            },
        };
        for key in keys {
            if seen.contains(&key) || ops.is_residual(&key) {
                continue;
            }
            if let Some(record) = recipes.find(&key)
                && !(rules_first && ops.rules_take(&key))
            {
                out.push(target(key, record));
            }
        }
    }
    Ok(out)
}

/// vk5l WP2: one solved (or cached) recipe key of a prefill.
#[derive(Clone, Debug)]
pub struct RecipePrefillEntry {
    pub target: RecipeTarget,
    /// `solved`, `memo`, `prefilled`, `user_cache`, or the failure text.
    pub source: Result<super::recipes::RelationSource, PError>,
    pub seconds: f64,
    pub children: usize,
    pub relation_digest: Option<String>,
}

/// vk5l WP2: solve every recipe key of a payload ([`custom_payload_recipe_keys`],
/// optionally only the records whose id contains `only`) with `threads`
/// worker threads into the relation caches in force (the user cache root,
/// `recipes::set_recipe_cache_roots`): each fresh relation is saved at once,
/// so an interrupted prefill resumes where it stopped (cached keys are hits).
/// The caller installs the engine solver with as many workers
/// (`recipes::override_recipe_solver`). Failures are reported per key.
pub fn custom_payload_recipe_prefill(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
    threads: usize,
    only: Option<&str>,
    progress: &(dyn Fn(&RecipePrefillEntry) + Sync),
) -> Result<Vec<RecipePrefillEntry>, PError> {
    let ops = custom_owner_ops(presentation, payload, meta)?;
    let Some(recipes) = ops.recipe_dispatch() else {
        return Ok(Vec::new());
    };
    let targets: Vec<RecipeTarget> = recipe_targets(&*ops)?
        .into_iter()
        .filter(|target| only.is_none_or(|text| target.recipe_id.contains(text)))
        .collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: std::sync::Mutex<Vec<Option<RecipePrefillEntry>>> =
        std::sync::Mutex::new(vec![None; targets.len()]);
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1).min(targets.len().max(1)) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(target) = targets.get(index) else {
                        break;
                    };
                    let started = std::time::Instant::now();
                    let solved = recipes.relation(target.record, &target.key);
                    let entry = RecipePrefillEntry {
                        target: target.clone(),
                        seconds: started.elapsed().as_secs_f64(),
                        children: solved.as_ref().map_or(0, |(r, _)| r.children.len()),
                        relation_digest: solved
                            .as_ref()
                            .ok()
                            .and_then(|(r, _)| r.relation_digest.clone()),
                        source: solved.map(|(_, source)| source),
                    };
                    progress(&entry);
                    results
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)[index] = Some(entry);
                }
            });
        }
    });
    Ok(results
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .into_iter()
        .flatten()
        .collect())
}

/// vk5l WP2 producer: one key of [`custom_payload_relation_produce`].
#[derive(Clone, Debug)]
pub struct RelationProduceEntry {
    /// The key in the TABLE frame (as given).
    pub key_table: Vec<i64>,
    pub outside_certified_set: bool,
    /// The family id that solved it (or the source of a stored entry).
    pub source: Result<Option<String>, PError>,
    pub seconds: f64,
    pub children: usize,
    pub relation_digest: Option<String>,
}

/// vk5l WP2: the recipe dispatch of a boxed payload WITHOUT building its
/// owner program (no chart is prepared, the certified set is not decoded):
/// the bundle (records or the relation binding) from the payload's family
/// source, its caches opened under the roots in force. `None` without one.
pub fn custom_payload_recipe_dispatch(
    presentation: &Presentation,
    payload: &[u8],
) -> Result<Option<RecipeDispatch>, PError> {
    let source = custom_payload_family_source(payload)?;
    match super::recipes::recipes_of_source(&source)? {
        Some(bundle) => Ok(Some(RecipeDispatch::new(
            bundle,
            presentation.slots.len(),
            presentation.family.fingerprint(),
            presentation.family.coefficient_context(),
            0,
        )?)),
        None => Ok(None),
    }
}

/// vk5l WP2 producer (plan/ARTIFACT_MANIFEST.md): an explicit relation at
/// every key of `keys_table` (TABLE frame) of a boxed payload,
/// [`RecipeDispatch::produce`], `threads` workers, on the light dispatch
/// ([`custom_payload_recipe_dispatch`]: the owner program is never built, so
/// a node such as T266 needs its payload bytes only); `outside[i]` marks
/// keys outside the certified set (entry diagnostics). Each winner is written
/// to the writable relation cache root in force at once (the caller sets it
/// and the solver), so a rerun resumes. With `closure` (the certified set)
/// only relations whose top-sector right-hand side stays in it are kept.
/// Failures are reported per key.
#[allow(clippy::too_many_arguments)]
pub fn custom_payload_relation_produce(
    presentation: &Presentation,
    payload: &[u8],
    keys_table: &[Vec<i64>],
    outside: &[bool],
    depths: &[u8],
    closure: Option<&CertifiedKeySet>,
    threads: usize,
    progress: &(dyn Fn(&RelationProduceEntry) + Sync),
) -> Result<Vec<RelationProduceEntry>, PError> {
    let recipes = custom_payload_recipe_dispatch(presentation, payload)?.ok_or_else(|| {
        PError::Unsupported("the payload carries no recipe / relation binding".to_owned())
    })?;
    let recipes = &recipes;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: std::sync::Mutex<Vec<Option<RelationProduceEntry>>> =
        std::sync::Mutex::new(vec![None; keys_table.len()]);
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1).min(keys_table.len().max(1)) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(key_table) = keys_table.get(index) else {
                        break;
                    };
                    let key = recipes.bundle().to_presentation(key_table);
                    let outside = outside.get(index).copied().unwrap_or(false);
                    let started = std::time::Instant::now();
                    let solved = recipes.produce(&key, depths, outside, closure);
                    let entry = RelationProduceEntry {
                        key_table: key_table.clone(),
                        outside_certified_set: outside,
                        seconds: started.elapsed().as_secs_f64(),
                        children: solved
                            .as_ref()
                            .ok()
                            .and_then(Option::as_ref)
                            .map_or(0, |(relation, _)| relation.children.len()),
                        relation_digest: solved
                            .as_ref()
                            .ok()
                            .and_then(Option::as_ref)
                            .and_then(|(relation, _)| relation.relation_digest.clone()),
                        source: solved.map(|found| found.map(|(_, id)| id)),
                    };
                    progress(&entry);
                    results
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)[index] = Some(entry);
                }
            });
        }
    });
    Ok(results
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .into_iter()
        .flatten()
        .collect())
}

/// vk5l WP2: [`RecipeDispatch::solve_outside`] at `key` (presentation slots)
/// on a boxed payload with recipes (tools, tests): the relation and the id
/// of the recipe family that solved it.
pub fn custom_payload_solve_outside(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
    key: &[i64],
) -> Result<Option<(Arc<super::recipes::Relation>, String)>, PError> {
    let ops = custom_owner_ops(presentation, payload, meta)?;
    let recipes = ops
        .recipe_dispatch()
        .ok_or_else(|| PError::Unsupported("the payload carries no recipe records".to_owned()))?;
    recipes.solve_outside(key)
}

fn custom_owner_ops(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
) -> Result<Box<dyn CustomOwnerOps>, PError> {
    let arity = presentation.slots.len();
    if !crate::compiled_runtime_arities().contains(&arity) {
        return Err(PError::Unsupported(format!(
            "custom owner arity {arity} is not compiled into this RustRed (registered: {:?}); \
             rebuild with RUSTRED_RUNTIME_ARITIES including {arity} (feature runtime-arity-selection)",
            crate::compiled_runtime_arities()
        )));
    }
    check_custom_owner(presentation, meta)?;
    macro_rules! dispatch {
        ($($n:literal),*) => {
            match crate::campaign_storage_arity(arity) {
                $($n => build::<$n>(presentation, payload, meta, true, None)
                    .map(|step| Box::new(step) as Box<dyn CustomOwnerOps>),)*
                storage => Err(PError::Unsupported(format!(
                    "custom owner arity {arity} has no compiled storage (width {storage})"
                ))),
            }
        };
    }
    with_candidate_runtime_arities!(dispatch)
}

/// vk5l WP1 (e): what loading one Custom owner takes ([`custom_payload_load`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CustomPayloadLoad {
    /// Seconds to build the owner program with every chart prepared.
    pub build_seconds: f64,
    /// The boxed node, if any.
    pub node: Option<String>,
    /// Keys of the certified set (0 without one).
    pub certified_keys: usize,
    /// Bytes the decoded certified set holds.
    pub certified_heap_bytes: usize,
}

/// vk5l WP1 (e): build the owner program of one payload as a library does on
/// its first use (every chart prepared, the certified set decoded) and report
/// it; the caller reads the process memory around it.
pub fn custom_payload_load(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
) -> Result<CustomPayloadLoad, PError> {
    let started = std::time::Instant::now();
    let ops = custom_owner_ops(presentation, payload, meta)?;
    let build_seconds = started.elapsed().as_secs_f64();
    let certified = ops.certified_set();
    Ok(CustomPayloadLoad {
        build_seconds,
        node: ops.box_record().map(|record| record.node.clone()),
        certified_keys: certified.map_or(0, CertifiedKeySet::len),
        certified_heap_bytes: certified.map_or(0, CertifiedKeySet::heap_bytes),
    })
}

/// What [`verify_custom_payload`] checked on one payload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CustomPayloadCheck {
    pub charts: usize,
    pub rules: usize,
    /// The order is support-primary (else rank-gated or two-sided).
    pub support_primary: bool,
    pub witness_keys: usize,
    /// Apply children strictly below their key in the owner order.
    pub same_sector_children: usize,
    /// Route children on strict subsectors of the owner support.
    pub subsector_children: usize,
    /// Witness keys that are residuals of the owner.
    pub terminals: usize,
    /// boxed-node: witness keys inside a partial box without rule (skipped).
    pub open_box_keys: usize,
    /// boxed-node, mixed box (point rules + parametric rules): box keys
    /// stepped by the closure check (every non-terminal key of the box).
    /// vk5l WP1: with a certified set, every non-terminal certified key.
    pub box_keys_stepped: usize,
    /// vk5l WP1: keys of the certified set (0 without one).
    pub certified_keys: usize,
    /// vk5l WP2: keys the dispatch sends to a recipe (each solved in
    /// process, or read from a relation cache, while the box is stepped).
    pub recipe_keys: usize,
}

/// The load-time checks of a Custom owner (`descent::check` items 1, 2 and 7)
/// on one payload and its presentation, without a library: the hard guard
/// and chart rule ([`check_custom_owner`]); every chart prepared through the
/// solver's admission; an order that is support-primary or rank-gated for an
/// integer owner and two-sided exactly on the eps axes of an eps owner; and
/// the descent witness box ([`super::descent::custom_witness_keys`]): every
/// child of a step is an Apply key of the support strictly lower in the owner
/// order or a key of a strict subsector, every terminal a residual.
pub fn verify_custom_payload(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
) -> Result<CustomPayloadCheck, PError> {
    let summary = inspect_custom_payload(payload)?;
    let ops = custom_owner_ops(presentation, payload, meta)?;
    let (support, forced, arity) = (ops.support(), ops.forced(), ops.arity());
    let fail = |detail: String| {
        PError::MalformedLibrary(format!(
            "custom payload on presentation {}: {detail}",
            presentation.id.0
        ))
    };
    let policy = OrderingPolicy::try_from_stable_id(&summary.ordering)
        .map_err(|error| fail(format!("order {}: {error}", summary.ordering)))?;
    let program_axes = policy
        .program()
        .map_or(0, |program| mask(program.two_sided()));
    if program_axes != forced || summary.two_sided_axes != forced {
        return Err(fail(format!(
            "the order is two-sided on {program_axes:#x}, the eps axes are {forced:#x}"
        )));
    }
    let support_primary = policy.is_support_primary();
    if forced == 0 && !support_primary && !super::descent::is_rank_gated(&policy, support) {
        return Err(fail(format!(
            "the order {} is neither support-primary nor rank-gated",
            summary.ordering
        )));
    }
    let mut check = CustomPayloadCheck {
        charts: summary.charts.len(),
        rules: summary.rules(),
        support_primary,
        ..CustomPayloadCheck::default()
    };
    let support_of = |powers: &[i64]| {
        (powers.iter().enumerate())
            .filter(|&(_, &power)| power > 0)
            .fold(forced, |mask, (slot, _)| mask | 1 << slot)
    };
    for key in super::descent::custom_witness_keys(arity, support, forced) {
        // boxed-node: a boxed owner is checked inside its box only.
        if ops.box_contains(&key) == Some(false) {
            continue;
        }
        let order = ops.order_of(&key)?;
        let applied = match ops.apply_powers(&key) {
            // A partial box (pilot table) has box keys without rule yet.
            Err(PError::Uncovered { .. }) if ops.box_partial() => {
                check.open_box_keys += 1;
                continue;
            }
            other => other?,
        };
        match applied {
            Applied::Terminal => {
                if !ops.is_residual(&key) {
                    return Err(fail(format!("the terminal {key:?} is no residual")));
                }
                check.terminals += 1;
            }
            Applied::Children(children) => {
                for (child, _) in children {
                    let child_support = support_of(&child);
                    if child_support == support {
                        if ops.order_of(&child)? >= order {
                            return Err(fail(format!(
                                "key {key:?}: the child {child:?} does not descend"
                            )));
                        }
                        check.same_sector_children += 1;
                    } else if child_support & !support == 0 {
                        check.subsector_children += 1;
                    } else {
                        return Err(fail(format!(
                            "key {key:?}: the child {child:?} leaves the support"
                        )));
                    }
                }
            }
        }
        check.witness_keys += 1;
    }
    // boxed-node, mixed box: the importer cannot evaluate parametric rules, so
    // the closure of the box is checked here by stepping every box key: a
    // rule (point or parametric, first match) applies and every child on the
    // chart lies in the box.
    // vk5l WP1: with a certified set, the closure of the SET is checked the
    // same way (every certified key stepped, every chart child certified):
    // the set, not the layer box, is the dispatch domain.
    let certified = ops.certified_set();
    check.certified_keys = certified.map_or(0, CertifiedKeySet::len);
    check.recipe_keys = recipe_targets(&*ops)?.len();
    if let Some(record) = ops
        .box_record()
        .filter(|record| record.complete && (record.parametric_rules > 0 || certified.is_some()))
    {
        let keys: Vec<Vec<i64>> = match certified {
            Some(set) => set.keys().collect(),
            None => record
                .definition
                .keys(&record.chart, super::table_import::MAX_BOX_KEYS)
                .map_err(|detail| fail(format!("boxed node {}: {detail}", record.node)))?,
        };
        let inside = |key: &[i64]| match certified {
            Some(set) => set.contains(key),
            None => record.contains(key),
        };
        let domain = match certified {
            Some(set) => format!("its certified key set ({} keys)", set.len()),
            None => record.describe(),
        };
        // vk5l WP6: RUSTRED_P_CHECK_THREADS=<n> steps the keys on n threads
        // (contiguous key ranges over the shared owner; default 1 = in order).
        // The counts are the same; on a failure the one of the smallest key
        // index is reported, as the sequential check would.
        let threads = std::env::var("RUSTRED_P_CHECK_THREADS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(1)
            .min(keys.len().max(1));
        let step = |key: &Vec<i64>| -> Result<bool, PError> {
            if ops.is_residual(key) {
                return Ok(false);
            }
            let applied = ops.apply_powers(key).map_err(|error| match error {
                // vk5l WP2: a recipe failure is reported as it is.
                error @ PError::RecipeFailed(_) => error,
                error => fail(format!(
                    "boxed node {}: the box key {key:?} has no rule ({error})",
                    record.node
                )),
            })?;
            if let Applied::Children(children) = applied {
                for (child, _) in children {
                    if support_of(&child) == support && !inside(&child) {
                        return Err(fail(format!(
                            "boxed node {}: the box is not closed: the rule of {key:?} gives {child:?} outside {domain}",
                            record.node,
                        )));
                    }
                }
            }
            Ok(true)
        };
        let chunk = keys.len().div_ceil(threads).max(1);
        let failed = std::sync::atomic::AtomicUsize::new(usize::MAX);
        let results: Vec<ChunkCheck> = std::thread::scope(|scope| {
            let handles: Vec<_> = keys
                .chunks(chunk)
                .enumerate()
                .map(|(part, slice)| {
                    let (step, failed) = (&step, &failed);
                    scope.spawn(move || {
                        let mut stepped = 0usize;
                        for (offset, key) in slice.iter().enumerate() {
                            let index = part * chunk + offset;
                            if index > failed.load(std::sync::atomic::Ordering::Relaxed) {
                                break;
                            }
                            match step(key) {
                                Ok(true) => stepped += 1,
                                Ok(false) => {}
                                Err(error) => {
                                    failed.fetch_min(index, std::sync::atomic::Ordering::Relaxed);
                                    return (part, Err((index, error)));
                                }
                            }
                        }
                        (part, Ok(stepped))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("a check thread panicked"))
                .collect()
        });
        let mut first_error: Option<(usize, PError)> = None;
        for (_, result) in results {
            match result {
                Ok(stepped) => check.box_keys_stepped += stepped,
                Err((index, error)) => {
                    if first_error.as_ref().is_none_or(|(at, _)| index < *at) {
                        first_error = Some((index, error));
                    }
                }
            }
        }
        if let Some((_, error)) = first_error {
            return Err(error);
        }
    }
    Ok(check)
}

/// One seed reduced by the owner's rules alone ([`replay_custom_payload`]).
#[derive(Clone, Debug)]
pub struct CustomReplay {
    pub seed: Vec<i64>,
    /// Coefficients of the owner's residuals, exact in `Q(d)`.
    pub residuals: Vec<(Vec<i64>, Coefficient)>,
    /// Keys of strict subsectors of the owner support (Route keys in a
    /// library), with their coefficients.
    pub boundary: Vec<(Vec<i64>, Coefficient)>,
    /// Rule applications.
    pub steps: usize,
    /// Keys still to reduce when the replay stopped at its step cap
    /// (`RUSTRED_P_REPLAY_MAX_STEPS`, a diagnostic: e.g. one step checks the
    /// seed's own rule application); empty for a complete replay.
    pub open: Vec<(Vec<i64>, Coefficient)>,
    /// Wall seconds of this seed's replay.
    pub seconds: f64,
}

/// Each seed (a key of the owner support) reduced with the owner's program,
/// exactly as its library steps do (`apply_prepared_owner` on the prepared
/// charts, keys in descending owner order, each key expanded once with the
/// sum of its weights): the result is the seed in terms of the owner's
/// residuals plus keys of strict subsectors, which a library would route on.
/// A child that does not descend fails.
pub fn replay_custom_payload(
    presentation: &Presentation,
    payload: &[u8],
    meta: &CustomOwnerMeta,
    seeds: &[Vec<i64>],
) -> Result<Vec<CustomReplay>, PError> {
    let ops = custom_owner_ops(presentation, payload, meta)?;
    let (support, forced) = (ops.support(), ops.forced());
    let support_of = |powers: &[i64]| {
        (powers.iter().enumerate())
            .filter(|&(_, &power)| power > 0)
            .fold(forced, |mask, (slot, _)| mask | 1 << slot)
    };
    let context = presentation.family.coefficient_context();
    let add =
        |map: &mut BTreeMap<Vec<i64>, Coefficient>, key: Vec<i64>, value: Coefficient| match map
            .get_mut(&key)
        {
            Some(slot) => *slot = &*slot + &value,
            None => {
                map.insert(key, value);
            }
        };
    let max_steps: Option<usize> = std::env::var("RUSTRED_P_REPLAY_MAX_STEPS")
        .ok()
        .and_then(|value| value.trim().parse().ok());
    let mut replays = Vec::with_capacity(seeds.len());
    for seed in seeds {
        if support_of(seed) != support {
            return Err(PError::Contract(format!(
                "seed {seed:?} is not on the owner support {support:#x}"
            )));
        }
        let mut queue: BTreeMap<(crate::sector::ComplexityKey, Vec<i64>), Coefficient> =
            BTreeMap::new();
        queue.insert((ops.order_of(seed)?, seed.clone()), context.one());
        let (mut residuals, mut boundary) = (BTreeMap::new(), BTreeMap::new());
        let mut steps = 0;
        let started = std::time::Instant::now();
        while let Some(((order, key), weight)) = queue.pop_last() {
            if weight.is_zero() {
                continue;
            }
            if max_steps.is_some_and(|max| steps >= max) {
                queue.insert((order, key), weight);
                break;
            }
            steps += 1;
            match ops.apply_powers(&key)? {
                Applied::Terminal => add(&mut residuals, key, weight),
                Applied::Children(children) => {
                    for (child, coefficient) in children {
                        let value = &weight * &coefficient;
                        if support_of(&child) == support {
                            let child_order = ops.order_of(&child)?;
                            if child_order >= order {
                                return Err(PError::MalformedLibrary(format!(
                                    "replay of {seed:?}: the child {child:?} of {key:?} does not descend"
                                )));
                            }
                            match queue.get_mut(&(child_order.clone(), child.clone())) {
                                Some(slot) => *slot = &*slot + &value,
                                None => {
                                    queue.insert((child_order, child), value);
                                }
                            }
                        } else {
                            add(&mut boundary, child, value);
                        }
                    }
                }
            }
        }
        let nonzero = |map: BTreeMap<Vec<i64>, Coefficient>| -> Vec<(Vec<i64>, Coefficient)> {
            map.into_iter()
                .filter(|(_, value)| !value.is_zero())
                .collect()
        };
        let open = queue
            .into_iter()
            .map(|((_, key), value)| (key, value))
            .collect();
        replays.push(CustomReplay {
            seed: seed.clone(),
            residuals: nonzero(residuals),
            boundary: nonzero(boundary),
            steps,
            open: nonzero(open),
            seconds: started.elapsed().as_secs_f64(),
        });
    }
    Ok(replays)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The per-(thread, family) analyzer cache gives the proofs of a fresh analyzer, also on a pool worker
    /// (where the zero analysis must stay sequential: it runs under an owner program's OnceLock).
    #[test]
    fn cached_analyzer_zero_certificates_equal_a_fresh_analysis() {
        let library = super::super::testing::boxed_kite_library().unwrap();
        let presentation = (library.presentations().iter())
            .max_by_key(|p| p.slots.len())
            .unwrap()
            .clone();
        let support = (1_u64 << presentation.slots.len()) - 1;
        let first = zero_certificates(&presentation, support).unwrap();
        let again = zero_certificates(&presentation, support).unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let on_pool = pool
            .install(|| zero_certificates(&presentation, support))
            .unwrap();
        assert!(!first.is_empty());
        assert_eq!(format!("{first:?}"), format!("{again:?}"));
        assert_eq!(format!("{first:?}"), format!("{on_pool:?}"));
    }

    fn keys(powers: &[&[i64]]) -> Vec<IntegralKey> {
        (powers.iter())
            .map(|powers| IntegralKey::try_new(powers.iter().copied()).unwrap())
            .collect()
    }

    /// Batch 6: a payload's guard stamp is read off its solver policy; Custom
    /// owners accept stamped and pre-fix (unstamped) unrestricted policies and
    /// still refuse restricted ones.
    #[test]
    fn custom_owners_accept_guard_stamped_and_pre_fix_policies() {
        for (policy, version) in [
            (DEFAULT_SOLVER_POLICY.to_owned(), 1),
            (format!("{DEFAULT_SOLVER_POLICY}{BUNDLE_GUARD_TAG}"), 2),
            ("ordinary-source-port-numerical-depth-0-v1".to_owned(), 1),
            (
                format!("ordinary-source-port-numerical-depth-3-v1{BUNDLE_GUARD_TAG}"),
                2,
            ),
        ] {
            assert!(unrestricted(&policy), "{policy}");
            assert_eq!(bundle_guard_version(&policy).0, version, "{policy}");
        }
        for policy in [
            format!(
                "ordinary-source-port-numerical-depth-0-max-numerator-rank-2-v1{BUNDLE_GUARD_TAG}"
            ),
            format!("{DEFAULT_SOLVER_POLICY}+witness-guards-v3"),
            format!("{BUNDLE_GUARD_TAG}{DEFAULT_SOLVER_POLICY}"),
        ] {
            assert!(!unrestricted(&policy), "{policy}");
        }
    }

    /// Plan M2 sec.3.4: an eps owner's residuals sit at `n = 1` on every eps
    /// axis; an integer owner (no forced axis) is not constrained.
    #[test]
    fn eps_residuals_sit_at_n_equal_one() {
        check_residual_positions(0b1, &keys(&[&[1, 1, 1, 1, 1]])).unwrap();
        check_residual_positions(0b101, &keys(&[&[1, 2, 1, 0]])).unwrap();
        check_residual_positions(0, &keys(&[&[2, 1, 0], &[1, 1, -1]])).unwrap();
        for (forced, powers) in [
            (0b1, [0_i64, 1, 1, 1, 1]),
            (0b1, [2, 1, 1, 1, 1]),
            (0b100, [1, 1, -1, 1, 1]),
        ] {
            assert_eq!(
                check_residual_positions(forced, &keys(&[&powers])),
                Err(PError::Generation(format!(
                    "eps custom owner residual {powers:?} is off n = 1 on the eps axes {forced:#x}"
                )))
            );
        }
    }
}
