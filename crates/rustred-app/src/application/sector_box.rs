//! `sector-box-reduce`: reduction with the sector-box engine
//! ([`rustred::solver::sector_box`]) at fixed rational values of all
//! parameters but one, with optional closure under a parameter derivative.
//!
//! One request (schema [`SECTOR_BOX_REDUCE_SPEC_SCHEMA`]) names a family in
//! the `rustred.project.toml.v1` format, the targets and the engine options.
//! The modular phase (seeding, elimination, master selection) runs once. With
//! `derivative_slot = s` it is repeated until the demand is closed under
//! `I[a] -> I[a + e_s]` for every master with `a_s > 0`, so that the result
//! also reduces the derivative of every master with respect to the mass on
//! line `s` (the differential equation is assembled by the caller from
//! `d/dm I[a] = a_s I[a + e_s]`). Then, for every value of the dimension
//! in `d_list`, the finite-field lane reconstructs every coefficient exactly
//! in the free parameter, verified at a fresh prime, and writes
//! `solution-<d>.json` (`rustred-harness-solution.v1`). A probabilistic
//! certificate is checked at a prime that is neither a reconstruction nor a
//! verification prime of that solution.
//!
//! With `checkpoint_dir` the modular phase is saved after it completes
//! (session codec, bound to the family, the router, the options and the
//! request) together with the closed target list, and finite-field probes
//! are logged; a restarted request resumes from both. The output is labelled
//! `uncertified-sector-box`: the certificate is probabilistic.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rustred::family::IntegralFamily;
use rustred::sector::CutConstraint;
use rustred::solver::SolverError;
use rustred::solver::sector_box::{
    BoxLaportaSession, BoxLimits, BoxOptions, CensusRouter, ColumnOrder, DEFAULT_PRIME,
    Elimination, ExplicitSample, FfOptions, IdentityRouter, MasterCheckMode, ModularReport,
    OrbitRouter, Route, SectorRouter, Seeding, SlotPriority, TubeOptions,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use symbolica::domains::integer::Integer;
use symbolica::domains::rational::Rational;

use super::AppError;
use super::input::prepare_input;
use super::lowering::lower_project;
use super::options::InputFormat;
use super::sector_box_merge as sector_merge;

pub const SECTOR_BOX_REDUCE_SPEC_SCHEMA: &str = "rustred.sector-box-reduce-spec.v1";
pub const SECTOR_BOX_REDUCE_REPORT_SCHEMA: &str = "rustred.sector-box-reduce-report.v1";
/// Family arities the command dispatches to (the engine is generic in the
/// storage width; each width is compiled once). 3 and 6 are covered by the
/// default tests, 10 and 15 by the ignored four- and five-loop goldens; 5, 9,
/// 14 and 20 are the propagator-family widths (one external momentum, 2-5
/// loops: L(L+3)/2 coordinates), 5 covered by the default tests.
pub const SECTOR_BOX_ARITIES: &[usize] = &[3, 5, 6, 9, 10, 14, 15, 20];
/// Default certificate prime: the engine's
/// [`rustred::solver::sector_box::DEFAULT_CERTIFICATE_PRIME`], `2^63 - 25`,
/// above every reconstruction and verification prime (they descend from
/// `2^62`) and distinct from the structure prime `2^61 - 1`.
pub use rustred::solver::sector_box::DEFAULT_CERTIFICATE_PRIME;
const CHECKPOINT_SCHEMA: &str = "rustred.sector-box-reduce-checkpoint.v1";

/// JSON request of `rustred sector-box-reduce`. Field names shared with
/// `litered-reduce` (`targets`, `preferred`, `seed`, `max_primes`,
/// `workers`) have the same meaning.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SectorBoxReduceSpec {
    pub schema: String,
    /// The family, a `rustred.project.toml.v1` file (`[family]` table; the
    /// top-level `parameters` list fixes the parameter order).
    pub family: PathBuf,
    /// Directory of the solutions (`solution-<d>.json`) and the report.
    pub out_dir: PathBuf,
    /// Integrals to reduce, in the family's denominator order.
    pub targets: Vec<Vec<i64>>,
    /// Preferred masters, forced to the easy end of the column order. One
    /// whose route onto its representative sector has several terms is
    /// dropped from the preferred set and reported (list it in `targets` to
    /// reduce it).
    #[serde(default)]
    pub preferred: Vec<Vec<i64>>,
    /// Expected master count per class (Kira id of the representative
    /// sector, as a decimal string): master check and growth trigger.
    #[serde(default)]
    pub expected: BTreeMap<String, usize>,
    /// Close the demand under `I[a] -> I[a + e_slot]` for masters with
    /// `a_slot > 0` (derivative in the mass of that line).
    #[serde(default)]
    pub derivative_slot: Option<usize>,
    /// Further derivative slots (one mass on several lines): the demand is
    /// closed under `I[a] -> I[a + e_s]` for every listed `s` with `a_s > 0`,
    /// so `d/dm I[a] = sum_s a_s I[a + e_s]` is reduced. Merged with
    /// `derivative_slot`. Serialised (and so part of the checkpoint key)
    /// only when non-empty, so specs without it keep their checkpoint key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derivative_slots: Vec<usize>,
    /// Cut lines (reverse unitarity): every sector that lacks one of them is
    /// zero. With `router = "identity"` only the sectors containing all cut
    /// lines are seeded and reduced (IBP only). With `router = "orbit"` the
    /// region is the set of sectors containing at least one image of the cut
    /// under the family's automorphism group, routed and symmetrised by that
    /// group ([`OrbitRouter`]). Either way the run reduces onto masters of
    /// its region; their coefficients equal the uncut ones only if every
    /// same-level relation cluster lies wholly inside or wholly outside the
    /// region, which is not checked (orbit cuts need `unverified_cuts`). The
    /// region is written to the report, to every explicit file and to every
    /// solution file (`region`, `complete: false`, `exactness`). Census
    /// routers are refused with cuts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cut_lines: Vec<usize>,
    /// Generator line sets (cluster quotients): a sector is non-zero iff it
    /// contains ALL lines of AT LEAST ONE generator (for `orbit`: of at least
    /// one image of a generator). The non-zero sectors are the union of the
    /// up-closures, an upward-closed set, so the quotient is consistent.
    /// `cut_lines` is the case of one generator; the two fields are exclusive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cut_generators: Vec<Vec<usize>>,
    /// WITHDRAWN (solve-cut, 2026-11-28): the census router projected onto a cut. Census class maps need not map the
    /// cut region onto itself, so this mode could drop masters of sectors containing the cut without notice
    /// (notes/solve/cutsym_check.md). `true` is refused with [`CUT_SYMMETRY_WITHDRAWN`]; use `router = "orbit"`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut_symmetry: bool,
    /// Spanning-set mode: one run per cut CLASS (cuts that are images of each other under the family's automorphism
    /// group give one class and one run with `router = "orbit"`; with `"identity"` every cut is its own class), each
    /// written to `out_dir/class-<i>/`, then merged at every explicit point into `out_dir/explicit-<i>.json`. Before
    /// any run the request is refused unless every non-zero sector that the targets can reach lies in the region of
    /// some class (see `allow_incomplete`). Exclusive with `cut_lines` / `cut_generators`; needs `explicit_points`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cut_classes: Vec<Vec<usize>>,
    /// Merge-only mode: the `out_dir`s of earlier cut runs of the same family, router, targets and explicit points
    /// (e.g. one detached run per class); nothing is computed, the explicit files are merged as for `cut_classes`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merge_runs: Vec<PathBuf>,
    /// With `cut_classes` / `merge_runs`: write the merged table even when some reachable non-zero sectors lie in no
    /// region; it is then labelled `complete: false` and lists them as `undetermined_sectors` (their masters'
    /// coefficients are unknown, NOT zero). Default: refuse.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_incomplete: bool,
    /// With `router = "orbit"`: the cut classes of the spanning set (line lists; their orbits under the family's
    /// automorphism group are the classes). The router then also uses the census maps (sector routes composed with
    /// automorphisms, and census automorphisms of representatives) that send every basis cut inside a sector to a
    /// basis cut of the same class: such maps preserve every region built from whole classes, so one basis serves
    /// the uncut run and every class run. Runs merged together must have the same basis cuts (`cut_classes` passes
    /// it to every class run; it must contain the classes' cuts). Empty (default): the automorphism group only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub basis_cuts: Vec<Vec<usize>>,
    /// Maximal closure rounds after the first modular phase (default 8); an
    /// unclosed demand after them is an error.
    #[serde(default)]
    pub closure_rounds: Option<usize>,
    /// Values of the family dimension, `"p/q"`; one solution each.
    #[serde(default)]
    pub d_list: Vec<String>,
    /// Further fixed parameters, name -> `"p/q"`.
    #[serde(default)]
    pub fixed: BTreeMap<String, String>,
    /// The free parameter; default: the only parameter not fixed.
    #[serde(default)]
    pub free: Option<String>,
    /// `"census-top"` (default; sector-symmetry census of the subsectors of
    /// `top_sector`), `"census"` (all slots), `"identity"` or `"orbit"` (the
    /// automorphism group of `top_sector` only: orbit routes and stabiliser
    /// rows; the router for cut regions, see `cut_lines`).
    #[serde(default)]
    pub router: Option<String>,
    /// Top sector (Kira id); default: the sector of the first target.
    #[serde(default)]
    pub top_sector: Option<u64>,
    /// Default `{"kind": "staircase", "s_pad": 0, "d_pad": 0, "max_growth": 3}`.
    #[serde(default)]
    pub seeding: Option<SeedingSpec>,
    #[serde(default)]
    pub truncate: Option<i16>,
    #[serde(default)]
    pub stability: Option<[u8; 3]>,
    /// `"report"` (default), `"grow"` or `"strict"`.
    #[serde(default)]
    pub master_check: Option<String>,
    #[serde(default)]
    pub settle_on_expected: bool,
    /// Rebuild the modular system from all seeds in one bottom-up batch at
    /// every seeding round after the first (growth and closure rounds),
    /// instead of incremental batches; same masters and rules, much less
    /// fill-in for derivative closures.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rebuild_rounds: bool,
    /// Write `supports.jsonl` to `out_dir`: one line per demanded integral
    /// with the masters of its reduced row at the first modular sample
    /// (cluster probes; no reconstruction needed).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub report_supports: bool,
    /// Two-pass derivative closure. Pass 1 is one `extend` with the targets
    /// (growth and closure round 0) and gives the masters. Pass 2 starts a
    /// fresh session (with `rebuild_rounds`) whose targets are the targets,
    /// and the derivative seeds `m + e_s` of every pass-1 master (and, with
    /// `two_pass_variants`, rank-1 numerator variants), with the pass-1
    /// masters preferred, so the closure is seeded up front in one
    /// bottom-up batch instead of incremental closure rounds. Needs
    /// derivative slots.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub two_pass: bool,
    /// With `two_pass`: also add the rank-1 numerator variants (one more
    /// numerator on any slot with power <= 0) of every dotted pass-1 master
    /// and derivative seed to the pass-2 targets (rule ii'; minimal bases,
    /// but every subsector inherits a rank-1 box).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub two_pass_variants: bool,
    /// Staircase growth without inheritance (`BoxOptions::growth_no_inherit`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub growth_no_inherit: bool,
    /// Closure seeding without own boxes for demand already inside its
    /// sector's region (`BoxOptions::closure_no_own_box`). Changes the master
    /// set (non-minimal, equivalent system).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closure_no_own_box: bool,
    /// Seed budget of the rebuilt batch for top-down staircase growth
    /// (`BoxOptions::growth_budget_seeds`; needs `growth_no_inherit` and
    /// `rebuild_rounds`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub growth_budget_seeds: Option<usize>,
    /// Start the growth at this map: a JSON list `[[sector_id, [dots, s]], ..]`
    /// (Kira ids), e.g. the `growth` of a round state or a predicted box.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_growth: Option<PathBuf>,
    /// Resume the growth series of the first modular `extend` from a round
    /// state written under `round_state_dir`: that round is planned, not
    /// eliminated again, and growth continues from its masters. Needs
    /// `rebuild_rounds`; the targets must be those of the interrupted run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_state: Option<PathBuf>,
    /// Write every seeding round's state (masters, growth map) as
    /// `round-<n>.json` to this directory (n counts rounds over the whole
    /// request). Output only: not part of the checkpoint key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_state_dir: Option<PathBuf>,
    /// Plan only: register the targets, plan the first round's seeds and boxes
    /// (with `initial_growth`) and then `plan_closure_targets`, without
    /// generating or eliminating rows; the report's `plan` gives the seed
    /// totals per number of lines and the status is `plan-only`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plan_only: bool,
    /// With `plan_only`: closure targets added after the first round's boxes
    /// exist (as a derivative-closure round would add them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan_closure_targets: Vec<Vec<i64>>,
    /// `"lines-rank-dots"` (default), `"lines-dots-rank"` or `"numeric"`.
    #[serde(default)]
    pub order: Option<String>,
    /// `"top"` (default; lines of `top_sector` first) or `"natural"`.
    #[serde(default)]
    pub slot_priority: Option<String>,
    #[serde(default)]
    pub tubes: Option<TubeSpec>,
    /// Lee-Pomeransky gate per sector (default true, as `BoxOptions`).
    #[serde(default)]
    pub lp_gate: Option<bool>,
    #[serde(default)]
    pub workers: Option<usize>,
    /// Seed of the modular sample.
    #[serde(default)]
    pub seed: Option<u64>,
    /// Finite-field lane: maximal primes per function, points per bunch,
    /// probe-point seed.
    #[serde(default)]
    pub max_primes: Option<usize>,
    #[serde(default)]
    pub ff_bunch: Option<usize>,
    #[serde(default)]
    pub ff_seed: Option<u64>,
    /// Default [`DEFAULT_CERTIFICATE_PRIME`].
    #[serde(default)]
    pub certificate_prime: Option<u64>,
    /// Also certify exactly over Q(free parameter) (can be expensive).
    #[serde(default)]
    pub exact_certificate: bool,
    #[serde(default)]
    pub checkpoint_dir: Option<PathBuf>,
    /// Opt-in caps; none by default.
    #[serde(default)]
    pub limits: LimitsSpec,
    /// Stop after the modular phase (masters and selection only).
    #[serde(default)]
    pub modular_only: bool,
    /// solve-core: explicit sample points after the modular phase (also with `modular_only`): the selected rows
    /// eliminated at each point modulo its prime ([`BoxLaportaSession::probe_explicit`]); every
    /// `(target, master)` value is written to `out_dir/explicit-<i>.json`. A point must give every family
    /// parameter. For oracle comparisons at one numeric point (no reconstruction).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub explicit_points: Vec<ExplicitPointSpec>,
    /// solve-core: explicit seeds (one index list per seed, any sectors), inserted before the first modular round,
    /// beside the planned boxes ([`BoxLaportaSession::add_explicit_seeds`]); with `explicit_seeds_file` (a JSON
    /// array of index lists, or one index list per line) as well. Use the smallest boxes (`kira-box` with `s = 0`,
    /// `d = 0`) to let the explicit set dominate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub explicit_seeds: Vec<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_seeds_file: Option<PathBuf>,
    /// solve-elim: forward step of the modular elimination, `"full"` (every pivot column of an inserted row
    /// substituted: the bottom-up Laporta / Kira pass; serial; the default since solve-t266, on the gate's evidence:
    /// P4L_NO1 census 271 s / 4.4 GB against 1,525 s / 15.3 GB, identical values everywhere) or `"lead"` (GPLU, the
    /// default before). Values do not depend on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elimination: Option<String>,
    /// solve-elim: with a routing router, routed integrals stay columns with one route row each instead of being
    /// expanded in every row ([`BoxOptions::route_rows`]). Same masters and values. Default (solve-t266): on with the
    /// census and orbit routers, off with the identity router (no routes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_rows: Option<bool>,
    /// solve-t266: with kira-box growth (`max_growth > 0`), a grown sector's dots pass down to its subsectors
    /// ([`BoxOptions::kira_growth_inherit`]). Default off: the growth stays in the grown sector's own box.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub growth_inherit: bool,
    /// solve-t266: demand seeding grows only the sectors above their expected (or LP) count
    /// ([`BoxOptions::growth_excess_only`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub growth_excess_only: bool,
    /// solve-t266: explicit seeds need not be closed under their sector's stabiliser (seed lists ranked towards a
    /// target; [`BoxOptions::explicit_seeds_asymmetric`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_seeds_asymmetric: bool,
    /// solve-rank: with `router = "orbit"`, symmetry (routes and automorphism rows) only for integrals of numerator rank
    /// at most this value; higher-rank integrals of routed sectors stay their own columns and need seeds of their own
    /// sector (`explicit_seeds`). Needs route rows. Every row stays an exact identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symmetry_max_rank: Option<i64>,
    /// solve-rank: with `router = "orbit"`, automorphism rows only for integrals of numerator rank at most this value;
    /// every integral is still routed. Exact (fewer relations, never a different value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automorphism_max_rank: Option<i64>,
    /// solve-t266: `"replay"` (default: a second elimination with pivot search) or `"kernel"` (the bunch kernel
    /// along the modular pivots, [`BoxOptions::second_sample_kernel`]) for the selection's second-sample master test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_sample: Option<String>,
    /// solve-t266: how explicit points build the selected rows: `"zp"` (default; rows built modulo the prime at the
    /// point by the modular pass's row factory, [`BoxLaportaSession::probe_explicit_zp`]) or `"exact"` (exact rows over
    /// Q(params) compiled at the point, [`BoxLaportaSession::probe_explicit`]: also checks the row instantiation, at the
    /// memory of the exact system). The values do not depend on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_rows: Option<String>,
    /// solve-t266: with `explicit_rows = "zp"`, eliminate the rows a second time with the independent reference
    /// elimination (Symbolica's reducer with pivot search) and refuse a disagreement. Default true; false skips it
    /// (the bunch kernel's own guards stay: prescribed pivots, structure, masters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_reference: Option<bool>,
    /// solve-t266 (gate of c9a2f178d): explicit opt-in for every cut path that cannot guarantee its result: `cut_classes`,
    /// `merge_runs`, and `cut_lines` / `cut_generators` with router `"orbit"`. A cut region gives the uncut coefficients
    /// of its masters only if every same-level relation cluster (integrals of non-nested sectors tied by relations from
    /// common supersectors, e.g. T266's 9-line corners or a massive line's tadpole-type relations) lies wholly inside
    /// or wholly outside it; the engine does not check this. Without the opt-in these requests are refused; with it the
    /// outputs never say `complete: true` and carry `exactness: "unverified"`. Families with a massive line are refused
    /// for orbit cuts and every merge even with the opt-in.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unverified_cuts: bool,
    /// solve-t266: drop the modular system (U, L) before the explicit points when nothing else needs it (no
    /// finite-field lane follows, i.e. `modular_only`). Default true; the values do not depend on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_modular: Option<bool>,
}

/// One explicit sample point: an odd prime below 2^63 (default 2^61 - 1) and every parameter's value
/// (`"p/q"` or an integer of any size).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExplicitPointSpec {
    #[serde(default)]
    pub prime: Option<u64>,
    pub values: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum SeedingSpec {
    Staircase {
        s_pad: u8,
        d_pad: u8,
        max_growth: u8,
    },
    Demand {
        extra_r: u8,
        extra_s: u8,
        max_growth: u8,
    },
    KiraBox {
        r: u8,
        s: u8,
        d: u8,
        /// solve-t266: growth steps per sector above its expected count
        /// ([`BoxOptions::kira_growth`]); 0 (default): final boxes.
        #[serde(default, skip_serializing_if = "is_zero_u8")]
        max_growth: u8,
    },
}

fn is_zero_u8(value: &u8) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TubeSpec {
    pub min_rank: u8,
    pub halo: u8,
    #[serde(default)]
    pub subsector_halo: Option<u8>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsSpec {
    pub max_rows: Option<usize>,
    pub max_columns: Option<usize>,
    pub max_u_nnz: Option<usize>,
    pub max_l_entries: Option<usize>,
    pub max_selected: Option<usize>,
    pub max_bytes: Option<usize>,
}

/// Outcome: the report, with `status` `"ok"`, `"modular-only"`, `"plan-only"`,
/// `"master-check-failed"` or `"certificate-failed"` (the last two are the
/// engine's verdicts; errors are returned as [`AppError`]).
#[derive(Clone, Debug)]
pub struct SectorBoxReduceOutcome {
    pub report: Value,
    pub status: &'static str,
}

fn parse_rational(text: &str) -> Result<Rational, AppError> {
    let parse = |part: &str| {
        part.trim()
            .parse::<i64>()
            .map_err(|_| AppError::input(format!("invalid rational {text:?}")))
    };
    let (numerator, denominator) = match text.split_once('/') {
        Some((n, d)) => (parse(n)?, parse(d)?),
        None => (parse(text)?, 1),
    };
    if denominator == 0 {
        return Err(AppError::input(format!("zero denominator in {text:?}")));
    }
    Ok(Rational::from((
        Integer::from(numerator),
        Integer::from(denominator),
    )))
}

pub(super) fn load_family(path: &Path) -> Result<Arc<IntegralFamily>, AppError> {
    let source = std::fs::read_to_string(path)
        .map_err(|e| AppError::input(format!("cannot read family {}: {e}", path.display())))?;
    super::validate_ingress(&source)?;
    let prepared = prepare_input(&source, InputFormat::Toml)?;
    let (_, _, _, lowered) = lower_project(prepared)?.into_parts();
    Ok(Arc::new(lowered.into_family()))
}

fn powers<const N: usize>(values: &[i64], arity: usize) -> Result<[i16; N], AppError> {
    if values.len() != arity {
        return Err(AppError::input(format!(
            "integral {values:?} has {} indices, the family has {arity} denominators",
            values.len()
        )));
    }
    let mut out = [0i16; N];
    for (slot, &value) in values.iter().enumerate() {
        out[slot] = i16::try_from(value)
            .map_err(|_| AppError::input(format!("index {value} of {values:?} out of range")))?;
    }
    Ok(out)
}

fn sector_id(values: &[i16]) -> u64 {
    values
        .iter()
        .enumerate()
        .filter(|(_, value)| **value > 0)
        .map(|(slot, _)| 1u64 << slot)
        .sum()
}

fn engine(context: &str) -> impl Fn(SolverError) -> AppError + '_ {
    move |error| AppError::execution(format!("{context}: {error}"))
}

/// The options of the request; validates every enumerated field.
fn box_options(
    spec: &SectorBoxReduceSpec,
    top: u64,
    expected: &BTreeMap<u64, usize>,
) -> Result<BoxOptions, AppError> {
    let seeding = match spec.seeding.unwrap_or(SeedingSpec::Staircase {
        s_pad: 0,
        d_pad: 0,
        max_growth: 3,
    }) {
        SeedingSpec::Staircase {
            s_pad,
            d_pad,
            max_growth,
        } => Seeding::Staircase {
            s_pad,
            d_pad,
            max_growth,
        },
        SeedingSpec::Demand {
            extra_r,
            extra_s,
            max_growth,
        } => Seeding::Demand {
            extra_r,
            extra_s,
            max_growth,
        },
        SeedingSpec::KiraBox { r, s, d, .. } => Seeding::KiraBox { r, s, d },
    };
    let second_sample_kernel = match spec.second_sample.as_deref() {
        None | Some("replay") => false,
        Some("kernel") => true,
        Some(other) => {
            return Err(AppError::input(format!(
                "unknown second_sample {other:?} (replay, kernel)"
            )));
        }
    };
    let kira_growth = match spec.seeding {
        Some(SeedingSpec::KiraBox { max_growth, .. }) => max_growth,
        _ => 0,
    };
    if spec.growth_inherit && kira_growth == 0 {
        return Err(AppError::input(
            "growth_inherit applies to kira-box seeding with max_growth > 0",
        ));
    }
    if spec.growth_excess_only && !matches!(spec.seeding, Some(SeedingSpec::Demand { .. })) {
        return Err(AppError::input(
            "growth_excess_only applies to demand seeding (kira-box growth always uses the excess rule)",
        ));
    }
    let master_check = match spec.master_check.as_deref() {
        None | Some("report") => MasterCheckMode::Report,
        Some("grow") => MasterCheckMode::Grow,
        Some("strict") => MasterCheckMode::Strict,
        Some(other) => return Err(AppError::input(format!("unknown master_check {other:?}"))),
    };
    let order = match spec.order.as_deref() {
        None | Some("lines-rank-dots") => ColumnOrder::LinesRankDots,
        Some("lines-dots-rank") => ColumnOrder::LinesDotsRank,
        Some("numeric") => ColumnOrder::Numeric,
        Some(other) => return Err(AppError::input(format!("unknown order {other:?}"))),
    };
    let slot_priority = match spec.slot_priority.as_deref() {
        None | Some("top") => SlotPriority::TopSectorFirst(top),
        Some("natural") => SlotPriority::Natural,
        Some(other) => return Err(AppError::input(format!("unknown slot_priority {other:?}"))),
    };
    let elimination = match spec.elimination.as_deref() {
        Some("lead") => Elimination::Lead,
        None | Some("full") => Elimination::Full,
        Some(other) => {
            return Err(AppError::input(format!(
                "unknown elimination {other:?} (lead, full)"
            )));
        }
    };
    let mut sample = BoxOptions::default().sample;
    if let Some(seed) = spec.seed {
        sample.seed = seed;
    }
    let workers = spec.workers.unwrap_or(1);
    if workers == 0 {
        return Err(AppError::input("workers must be positive"));
    }
    // No hidden caps: every limit is off unless the request sets it.
    let cap = |value: Option<usize>| value.unwrap_or(usize::MAX);
    let limits = BoxLimits {
        max_rows: cap(spec.limits.max_rows),
        max_columns: cap(spec.limits.max_columns),
        max_u_nnz: cap(spec.limits.max_u_nnz),
        max_l_entries: cap(spec.limits.max_l_entries),
        max_selected: cap(spec.limits.max_selected),
        max_bytes: cap(spec.limits.max_bytes),
        wall: None,
    };
    Ok(BoxOptions {
        seeding,
        order,
        sample,
        stability: spec.stability.map(|[r, s, d]| (r, s, d)),
        workers,
        lp_gate: spec.lp_gate.unwrap_or(true),
        limits,
        truncate: spec.truncate,
        slot_priority,
        master_check,
        expected_counts: (!expected.is_empty()).then(|| Arc::new(expected.clone())),
        tubes: spec.tubes.map(|tubes| TubeOptions {
            min_rank: tubes.min_rank,
            halo: tubes.halo,
            subsector_halo: tubes.subsector_halo,
        }),
        settle_on_expected: spec.settle_on_expected,
        rebuild_rounds: spec.rebuild_rounds,
        report_supports: spec.report_supports,
        growth_no_inherit: spec.growth_no_inherit,
        closure_no_own_box: spec.closure_no_own_box,
        growth_budget_seeds: spec.growth_budget_seeds,
        elimination,
        route_rows: spec
            .route_rows
            .unwrap_or(spec.router.as_deref() != Some("identity")),
        kira_growth,
        kira_growth_inherit: spec.growth_inherit,
        growth_excess_only: spec.growth_excess_only,
        explicit_seeds_asymmetric: spec.explicit_seeds_asymmetric,
        second_sample_kernel,
        ..Default::default()
    })
}

/// Error text of the withdrawn `cut_symmetry` switch (solve-cut, 2026-11-28).
pub const CUT_SYMMETRY_WITHDRAWN: &str = "cut_symmetry is withdrawn: a census router projected onto a cut uses class maps that do \
not map the cut region onto itself, so masters of sectors containing the cut can be dropped without notice. Use router \
\"orbit\" with cut_lines / cut_generators (region = sectors containing an image of a cut under the family's automorphism \
group; the coefficients of the region's masters are the uncut ones only if every same-level relation cluster lies wholly \
inside or outside the region, which is not checked, hence unverified_cuts) and cut_classes / merge_runs for a spanning set, \
or reduce uncut";

/// Cut line lists as sector bits (validated).
fn cut_bits(lists: &[Vec<usize>], arity: usize) -> Result<Vec<u64>, AppError> {
    let mut generators = Vec::with_capacity(lists.len());
    for lines in lists {
        if lines.is_empty() {
            return Err(AppError::input(
                "a cut generator must contain at least one line",
            ));
        }
        let mut cut = 0u64;
        for &slot in lines {
            if slot >= arity {
                return Err(AppError::input(format!(
                    "cut line {slot} is not a slot of the {arity}-denominator family"
                )));
            }
            cut |= 1u64 << slot;
        }
        generators.push(cut);
    }
    Ok(generators)
}

fn bits_lines(bits: u64, arity: usize) -> Vec<usize> {
    (0..arity).filter(|&slot| bits >> slot & 1 == 1).collect()
}

/// The region a run determines: `router` (`"orbit"`, `"identity"` or `"uncut"`), the cuts whose up-closures form it
/// (`null` = every non-zero sector) and the order of the symmetry group used. `complete` is true only without cuts.
fn region_block(router: &str, cuts: Option<Vec<u64>>, group_order: usize, arity: usize) -> Value {
    json!({
        "router": router,
        "group_order": group_order,
        "cuts": cuts.as_ref().map(|cuts| cuts.iter().map(|&c| bits_lines(c, arity)).collect::<Vec<_>>()),
        "complete": cuts.is_none(),
        // solve-t266: a cut region's coefficients are the uncut ones only without relation clusters across it (unchecked).
        "exactness": if cuts.is_none() { "uncut" } else { UNVERIFIED_CUTS_EXACTNESS },
    })
}

/// The region block with the basis cuts (sorted, normalised line lists) and the number of basis classes.
fn with_basis_block(mut region: Value, basis: &[Vec<usize>], classes: usize) -> Value {
    let mut cuts: Vec<Vec<usize>> = basis
        .iter()
        .map(|c| {
            let mut c = c.clone();
            c.sort_unstable();
            c.dedup();
            c
        })
        .collect();
    cuts.sort();
    cuts.dedup();
    region["basis_cuts"] = json!(cuts);
    region["basis_classes"] = json!(classes);
    region
}

/// Run one `sector-box-reduce` request.
pub fn sector_box_reduce(spec: &SectorBoxReduceSpec) -> Result<SectorBoxReduceOutcome, AppError> {
    if spec.schema != SECTOR_BOX_REDUCE_SPEC_SCHEMA {
        return Err(AppError::input(format!(
            "sector-box-reduce spec schema must be {SECTOR_BOX_REDUCE_SPEC_SCHEMA}"
        )));
    }
    if spec.targets.is_empty() {
        return Err(AppError::input(
            "sector-box-reduce needs at least one target",
        ));
    }
    if spec.plan_only && spec.checkpoint_dir.is_some() {
        return Err(AppError::input("plan_only does not use checkpoint_dir"));
    }
    if spec.d_list.is_empty() && !spec.modular_only && !spec.plan_only {
        return Err(AppError::input(
            "d_list is empty: give at least one dimension value or set modular_only",
        ));
    }
    let family = load_family(&spec.family)?;
    let arity = family.denominator_count();
    macro_rules! dispatch {
        ($($n:literal),*) => {
            match arity {
                $($n => run::<$n>(spec, family),)*
                _ => Err(AppError::input(format!(
                    "sector-box-reduce supports family arities {SECTOR_BOX_ARITIES:?}, not {arity}"
                ))),
            }
        };
    }
    dispatch!(3, 5, 6, 9, 10, 14, 15, 20)
}

/// Routing restricted to a cut quotient without symmetry: a sector is non-zero iff it contains every line of at least
/// one generator (one generator = the `cut_lines` cut); every non-zero sector is its own representative (IBP only, the
/// symmetry-free basis). Cut runs WITH symmetry use [`OrbitRouter`] (router `"orbit"`), whose region is closed under the
/// family's automorphism group.
struct CutRouter {
    inner: Arc<IdentityRouter>,
    generators: Vec<u64>,
    fingerprint: [u8; 32],
}

impl CutRouter {
    fn keeps(&self, bits: u64) -> bool {
        self.generators.iter().any(|&g| g & !bits == 0)
    }

    fn sector_bits<const N: usize>(sector: &[bool; N]) -> u64 {
        (0..N)
            .filter(|&slot| sector[slot])
            .map(|slot| 1u64 << slot)
            .sum()
    }

    fn integral_bits<const N: usize>(n: &[i16; N]) -> u64 {
        (0..N)
            .filter(|&slot| n[slot] > 0)
            .map(|slot| 1u64 << slot)
            .sum()
    }
}

impl<const N: usize> SectorRouter<N> for CutRouter {
    fn representative(&self, sector: &[bool; N]) -> Option<[bool; N]> {
        if !self.keeps(Self::sector_bits(sector)) {
            return None;
        }
        <IdentityRouter as SectorRouter<N>>::representative(&self.inner, sector)
    }

    fn route(&self, n: &[i16; N]) -> Result<Route<N>, SolverError> {
        if !self.keeps(Self::integral_bits(n)) {
            return Ok(Vec::new());
        }
        <IdentityRouter as SectorRouter<N>>::route(&self.inner, n)
    }

    fn automorphism_rows(&self, _n: &[i16; N]) -> Result<Vec<Route<N>>, SolverError> {
        Ok(Vec::new())
    }

    fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    fn is_identity(&self) -> bool {
        true
    }
}

struct Report {
    fields: serde_json::Map<String, Value>,
    path: PathBuf,
    started: Instant,
}

impl Report {
    fn set(&mut self, key: &str, value: Value) {
        self.fields.insert(key.into(), value);
    }

    /// Written atomically after every phase, so a killed run leaves the last
    /// completed phase on disk.
    fn write(&mut self) -> Result<(), AppError> {
        self.set("wall_seconds", json!(self.started.elapsed().as_secs_f64()));
        let text = serde_json::to_string_pretty(&Value::Object(self.fields.clone()))
            .map_err(|e| AppError::execution(e.to_string()))?;
        write_atomic(&self.path, format!("{text}\n").as_bytes())
    }
}

fn read_json(path: &Path) -> Result<Value, AppError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| AppError::input(format!("cannot read {}: {e}", path.display())))?;
    serde_json::from_str(&text).map_err(|e| AppError::input(format!("{}: {e}", path.display())))
}

/// A growth map `[[sector_id, [dots, s]], ..]`.
fn read_growth(value: &Value) -> Result<BTreeMap<u64, (u8, u8)>, AppError> {
    let entries: Vec<(u64, (u8, u8))> = serde_json::from_value(value.clone())
        .map_err(|e| AppError::input(format!("growth map: {e}")))?;
    Ok(entries.into_iter().collect())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), AppError> {
    let part = path.with_extension("part");
    std::fs::write(&part, bytes)
        .and_then(|()| std::fs::rename(&part, path))
        .map_err(|e| AppError::execution(format!("cannot write {}: {e}", path.display())))
}

/// Failure of the modular phase: the strict master check (a verdict) or
/// any other error.
enum PhaseError {
    MasterCheck(String),
    Other(AppError),
}

/// The final modular report, the closed target list and the per-round log.
/// solve-rank (diagnostic, `RUSTRED_SB_ROUTE_BENCH=<file>`): route every
/// integral of the file (one index list per line, in file order, so the
/// router's memo is warm from the earlier lines as in a run) and print, per
/// integral, the route's terms and seconds and the automorphism rows' count,
/// terms and seconds. Results do not depend on it.
fn route_bench<const N: usize>(
    router: &dyn SectorRouter<N>,
    path: &std::path::Path,
    arity: usize,
) -> Result<(), AppError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| AppError::input(format!("route bench {}: {e}", path.display())))?;
    eprintln!(
        "[route-bench] key\tlines\tdots\trank\troute_terms\troute_s\tauto_rows\tauto_terms\tauto_s"
    );
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let values: Vec<i64> = serde_json::from_str(line)
            .map_err(|e| AppError::input(format!("route bench line {line:?}: {e}")))?;
        let n = powers::<N>(&values, arity)?;
        let lines = values.iter().filter(|&&p| p > 0).count();
        let dots: i64 = values.iter().filter(|&&p| p > 0).map(|&p| p - 1).sum();
        let rank: i64 = values.iter().filter(|&&p| p < 0).map(|&p| -p).sum();
        let clock = Instant::now();
        let route = router.route(&n).map_err(engine("route bench"))?;
        let route_s = clock.elapsed().as_secs_f64();
        let clock = Instant::now();
        let rows = router
            .automorphism_rows(&n)
            .map_err(engine("route bench"))?;
        let auto_s = clock.elapsed().as_secs_f64();
        let auto_terms: usize = rows.iter().map(Vec::len).sum();
        eprintln!(
            "[route-bench] {}\t{lines}\t{dots}\t{rank}\t{}\t{route_s:.6}\t{}\t{auto_terms}\t{auto_s:.6}",
            line.trim(),
            route.len(),
            rows.len()
        );
    }
    Ok(())
}

type ModularPhase<const N: usize> = (ModularReport<N>, Vec<[i16; N]>, Vec<Value>);

/// The modular phase with the derivative closure.
fn modular_phase<const N: usize>(
    session: &mut BoxLaportaSession<N>,
    targets: &[[i16; N]],
    preferred: &[[i16; N]],
    derivative_slots: &[usize],
    closure_rounds: usize,
) -> Result<ModularPhase<N>, PhaseError> {
    let clock = Instant::now();
    let mut final_targets = targets.to_vec();
    let mut log = Vec::new();
    let mut round = 0usize;
    loop {
        let report = session
            .extend(&final_targets, preferred)
            .map_err(|error| match error {
                SolverError::MasterCheck(message) => PhaseError::MasterCheck(message),
                other => PhaseError::Other(engine("modular phase")(other)),
            })?;
        if derivative_slots.is_empty() {
            return Ok((report, final_targets, log));
        }
        let mut known: BTreeSet<[i16; N]> = final_targets.iter().copied().collect();
        let mut added = 0usize;
        for master in &report.masters {
            for &slot in derivative_slots {
                if master[slot] > 0 {
                    let mut seed = *master;
                    seed[slot] += 1;
                    if known.insert(seed) {
                        final_targets.push(seed);
                        added += 1;
                    }
                }
            }
        }
        log.push(
            json!({"round": round, "masters": report.masters.len(), "added": added,
                        "targets": final_targets.len(), "seconds": clock.elapsed().as_secs_f64()}),
        );
        if std::env::var_os("RUSTRED_SB_PROGRESS").is_some() {
            eprintln!(
                "[sector-box] closure round {round}: {} masters, {added} new derivative seeds, {} targets, {:.1} s",
                report.masters.len(),
                final_targets.len(),
                clock.elapsed().as_secs_f64()
            );
        }
        if added == 0 {
            return Ok((report, final_targets, log));
        }
        if round == closure_rounds {
            return Err(PhaseError::Other(AppError::execution(format!(
                "the derivative closure is not closed after {closure_rounds} rounds ({added} new seeds in the last)"
            ))));
        }
        round += 1;
    }
}

/// Pass-2 targets of [`SectorBoxReduceSpec::two_pass`]: the targets and the
/// derivative seeds of the pass-1 masters; with `variants` also the rank-1
/// numerator variants (one more numerator on any slot with power <= 0) of
/// every dotted integral among the masters and derivative seeds.
fn two_pass_targets<const N: usize>(
    targets: &[[i16; N]],
    masters: &[[i16; N]],
    derivative_slots: &[usize],
    arity: usize,
    variants: bool,
) -> Vec<[i16; N]> {
    let mut known: BTreeSet<[i16; N]> = targets.iter().copied().collect();
    let mut out: Vec<[i16; N]> = targets.to_vec();
    let mut dotted = Vec::new();
    for master in masters {
        dotted.push(*master);
        for &slot in derivative_slots {
            if master[slot] > 0 {
                let mut seed = *master;
                seed[slot] += 1;
                dotted.push(seed);
                if known.insert(seed) {
                    out.push(seed);
                }
            }
        }
    }
    for integral in dotted.into_iter().filter(|_| variants) {
        if !integral[..arity].iter().any(|&power| power > 1) {
            continue;
        }
        for slot in 0..arity {
            if integral[slot] <= 0 {
                let mut variant = integral;
                variant[slot] -= 1;
                if known.insert(variant) {
                    out.push(variant);
                }
            }
        }
    }
    out
}

fn modular_json<const N: usize>(report: &ModularReport<N>, seconds: f64) -> Value {
    let check = &report.master_check;
    json!({
        "seconds": seconds,
        "masters": report.masters.iter().map(|m| m.to_vec()).collect::<Vec<_>>(),
        "master_check": {
            "passed": check.passed(),
            "extra": check.extra.iter().map(|m| m.to_vec()).collect::<Vec<_>>(),
            "unneeded": check.unneeded.iter().map(|m| m.to_vec()).collect::<Vec<_>>(),
            "missing": check.missing, "excess": check.excess, "per_class": check.per_class,
        },
        "demand": report.demand, "zero_demand": report.zero_demand,
        "selected_rows": report.selected_rows, "rounds": report.rounds, "growth": report.growth,
        "stable": report.stable, "truncate": report.truncate,
        "seeds": report.seeds, "hull_seeds": report.hull_seeds,
        "pivot_hash": report.pivot_hash, "selected_hash": report.selected_hash,
        "master_hash": report.master_hash,
    })
}

/// File name of the solution at `d = value`: `/` -> `_`, `-` -> `m`.
pub fn solution_file_name(value: &str) -> String {
    format!("solution-{}.json", file_safe(value))
}

/// The file name of a solution whose certificates did not all pass
/// (`solution-<d>.json.rejected`): kept for diagnosis. It does not end in
/// `.json`, so a `solution-*.json` glob never picks it up.
pub fn rejected_file_name(value: &str) -> String {
    format!("solution-{}.json.rejected", file_safe(value))
}

fn file_safe(value: &str) -> String {
    value.trim().replace('/', "_").replace('-', "m")
}

/// A certificate's verdict: `passed`; `refuted` (a reduction is not in the
/// span); or `no-verdict` (the certificate met only special points, or
/// could not run).
fn verdict<T>(result: &Result<T, SolverError>) -> &'static str {
    match result {
        Ok(_) => "passed",
        Err(SolverError::Certification(_)) => "refuted",
        Err(_) => "no-verdict",
    }
}

/// Runs the request with a report whose final state is always terminal: a
/// run that fails after the first report write leaves `status: "failed"`
/// with the error, never `"running"`.
/// solve-t266: the wording carried by every cut output with the `unverified_cuts` opt-in.
pub const UNVERIFIED_CUTS_EXACTNESS: &str = "unverified: the coefficients equal the uncut ones only if every same-level \
relation cluster lies wholly inside or wholly outside each region; the engine does not check this";

/// solve-t266: refusal text of the cut paths without the opt-in.
pub const UNVERIFIED_CUTS_REFUSED: &str = "cut_classes, merge_runs and orbit cut_lines / cut_generators are refused without \
\"unverified_cuts\": true: a cut region gives the uncut coefficients of its masters only if every same-level relation cluster \
(integrals of non-nested sectors tied by relations from common supersectors) lies wholly inside or wholly outside it, which is \
not checked (a merge of such regions was measured to drop or change masters: T266 key B, the massive P3L_NO fixture); reduce \
uncut, or set unverified_cuts to accept an unverified result";

/// solve-t266: refusal text for families with a massive line.
pub const MASSIVE_CUTS_REFUSED: &str = "orbit cuts and merges are refused on families with a line that is not provably massless \
(a denominator whose constant term is not the square of its external momentum, e.g. a mass, numeric or equal to an external \
invariant): their relation clusters cross cut regions (measured on the massive P3L_NO fixture: a master silently missing in a \
spanning merge); reduce uncut";

/// Whether some denominator is not provably massless. A massless line is `(sum_i a_i k_i + sum_e b_e p_e)^2`: its coefficient on
/// `k_i.k_i` is `a_i^2`, on `k_i.p_e` it is `2 a_i b_e`, and its constant is `sum_{e,f} b_e b_f G_ef` with the external Gram
/// matrix `G`, i.e. `sum_{e,f} c_ie c_if G_ef / (4 c_ii)` for any loop `i` with `c_ii != 0`. A denominator whose constant differs
/// from that (a mass `(k)^2 - z`, a numeric mass `(k)^2 - 1`, a mass equal to an external invariant `(k)^2 - z` with `q.q = -z`),
/// one without a `k_i.k_i` term (a linear propagator) and any failed exact operation count as massive (solve-rank, gate 2 R1;
/// before, only a constant depending on a parameter absent from the Gram matrix was detected). Only the LINES are checked
/// (the slots of `top`): a numerator never takes a positive power, so any quadratic form may serve as one (symmetry-adapted
/// numerators such as `k1.q` have no `k_i.k_i` term).
fn has_massive_line(family: &IntegralFamily, top: u64) -> bool {
    use rustred::family::ScalarProductCoordinate;
    let context = family.coefficient_context();
    let limits = rustred::algebra::ExactAlgebraLimits::default();
    let coordinates = family.coordinates();
    let gram = family.external_gram();
    let externals = family.external_count();
    let massless = |denominator: &rustred::family::AffineDenominator| -> Option<bool> {
        let coefficients = denominator.coefficients();
        let (diagonal, loop_index) =
            coordinates
                .iter()
                .enumerate()
                .find_map(|(slot, coordinate)| match coordinate {
                    ScalarProductCoordinate::LoopLoop { left, right }
                        if left == right && !coefficients[slot].is_zero() =>
                    {
                        Some((slot, *left))
                    }
                    _ => None,
                })?;
        let external: Vec<rustred::algebra::Coefficient> = (0..externals)
            .map(|e| {
                coordinates
                    .iter()
                    .position(|coordinate| {
                        *coordinate
                            == ScalarProductCoordinate::LoopExternal {
                                loop_index,
                                external_index: e,
                            }
                    })
                    .map_or_else(|| context.zero(), |slot| coefficients[slot].clone())
            })
            .collect();
        let mut sum = context.zero();
        for e in 0..externals {
            for f in 0..externals {
                let term = context.try_mul(&external[e], &external[f], limits).ok()?;
                let term = context.try_mul(&term, &gram[e][f], limits).ok()?;
                sum = context.try_add(&sum, &term, limits).ok()?;
            }
        }
        let four_diagonal = context
            .try_mul(&context.integer(4), &coefficients[diagonal], limits)
            .ok()?;
        let expected = context.try_div(&sum, &four_diagonal, limits).ok()?;
        let difference = context
            .try_sub(denominator.constant(), &expected, limits)
            .ok()?;
        Some(difference.is_zero())
    };
    family
        .denominators()
        .iter()
        .enumerate()
        .filter(|(slot, _)| top >> slot & 1 == 1)
        .any(|(_, denominator)| massless(denominator) != Some(true))
}

/// solve-t266: the cut paths that cannot guarantee their result need the opt-in; massive families are refused.
fn check_cut_paths(spec: &SectorBoxReduceSpec, family: &IntegralFamily) -> Result<(), AppError> {
    let merge = !spec.cut_classes.is_empty() || !spec.merge_runs.is_empty();
    let orbit_cut = spec.router.as_deref() == Some("orbit")
        && (!spec.cut_lines.is_empty()
            || !spec.cut_generators.is_empty()
            || !spec.cut_classes.is_empty());
    if !merge && !orbit_cut {
        return Ok(());
    }
    // The lines of every target count, not only those of the top sector (which defaults to the first target's sector):
    // a later target, or a top sector set too small, may hold a massive line.
    let lines = spec.targets.iter().fold(
        request_top(spec, family.denominator_count())?,
        |lines, target| lines | sector_merge::bits_of(target),
    );
    if has_massive_line(family, lines) {
        return Err(AppError::input(MASSIVE_CUTS_REFUSED));
    }
    if !spec.unverified_cuts {
        return Err(AppError::input(UNVERIFIED_CUTS_REFUSED));
    }
    Ok(())
}

fn run<const N: usize>(
    spec: &SectorBoxReduceSpec,
    family: Arc<IntegralFamily>,
) -> Result<SectorBoxReduceOutcome, AppError> {
    check_cut_paths(spec, &family)?;
    std::fs::create_dir_all(&spec.out_dir)
        .map_err(|e| AppError::input(format!("cannot create {}: {e}", spec.out_dir.display())))?;
    let mut out = Report {
        fields: serde_json::Map::new(),
        path: spec.out_dir.join("report.json"),
        started: Instant::now(),
    };
    out.set("schema", json!(SECTOR_BOX_REDUCE_REPORT_SCHEMA));
    out.set("status", json!("running"));
    out.set("label", json!("uncertified-sector-box"));
    out.write()?;
    let result = if spec.cut_classes.is_empty() && spec.merge_runs.is_empty() {
        run_phases::<N>(spec, family, &mut out)
    } else {
        run_classes::<N>(spec, family, &mut out)
    };
    if let Err(error) = &result {
        out.set("status", json!("failed"));
        out.set(
            "error",
            json!({"kind": error.kind().as_str(), "message": error.message()}),
        );
        // Best effort: the run's own error is the one returned.
        let _ = out.write();
    }
    result
}

/// The top sector of a request: `top_sector`, else the sector of the first target.
fn request_top(spec: &SectorBoxReduceSpec, arity: usize) -> Result<u64, AppError> {
    let first = spec
        .targets
        .first()
        .ok_or_else(|| AppError::input("sector-box-reduce needs at least one target"))?;
    let top = spec.top_sector.unwrap_or_else(|| {
        first
            .iter()
            .enumerate()
            .filter(|(_, p)| **p > 0)
            .map(|(slot, _)| 1u64 << slot)
            .sum()
    });
    if top >= 1u64 << arity {
        return Err(AppError::input(format!(
            "top_sector {top} is not a sector of the family"
        )));
    }
    Ok(top)
}

/// Non-zero sectors the targets can reach (subsectors of their sectors and, with a symmetry group, the images of
/// those), as sector bits, and those of them that lie in no region. `actions` are the group's slot actions (identity
/// only without symmetry); `zero` decides zero sectors.
fn coverage(
    targets: &[Vec<i64>],
    arity: usize,
    actions: &[Vec<usize>],
    zero: &IdentityRouter,
    regions: &[Option<Vec<u64>>],
) -> Result<(usize, Vec<u64>), AppError> {
    let image = |action: &[usize], bits: u64| -> u64 {
        (0..arity)
            .filter(|&s| bits >> s & 1 == 1)
            .map(|s| 1u64 << action[s])
            .sum()
    };
    let mut tops = BTreeSet::new();
    for target in targets {
        tops.insert(sector_merge::bits_of(target));
    }
    let mut reach = BTreeSet::new();
    let mut visited = BTreeSet::new();
    for top in tops {
        // every subset of the target's sector
        let lines = bits_lines(top, arity);
        for subset in 1u64..(1u64 << lines.len()) {
            let bits: u64 = (0..lines.len())
                .filter(|&i| subset >> i & 1 == 1)
                .map(|i| 1u64 << lines[i])
                .sum();
            if !visited.insert(bits) {
                continue;
            }
            for action in actions {
                let moved = image(action, bits);
                if reach.contains(&moved) {
                    continue;
                }
                if !zero.is_zero_bits(moved).map_err(engine("zero sectors"))? {
                    reach.insert(moved);
                }
            }
        }
    }
    let uncovered: Vec<u64> = reach
        .iter()
        .copied()
        .filter(|&bits| {
            !regions
                .iter()
                .any(|region| sector_merge::in_region(region, bits))
        })
        .collect();
    Ok((reach.len(), uncovered))
}

/// `cut_classes` / `merge_runs`: one run per cut class (or the given runs), then the merge at every explicit point,
/// after the spanning check.
fn run_classes<const N: usize>(
    spec: &SectorBoxReduceSpec,
    family: Arc<IntegralFamily>,
    out: &mut Report,
) -> Result<SectorBoxReduceOutcome, AppError> {
    if !spec.cut_classes.is_empty() && !spec.merge_runs.is_empty() {
        return Err(AppError::input("cut_classes and merge_runs are exclusive"));
    }
    if !spec.cut_lines.is_empty() || !spec.cut_generators.is_empty() {
        return Err(AppError::input(
            "cut_classes / merge_runs exclude cut_lines / cut_generators (each class is one cut)",
        ));
    }
    if spec.cut_symmetry {
        return Err(AppError::input(CUT_SYMMETRY_WITHDRAWN));
    }
    if spec.explicit_points.is_empty() && !spec.plan_only {
        return Err(AppError::input(
            "cut_classes / merge_runs merge explicit points: give explicit_points",
        ));
    }
    if spec.plan_only && !spec.merge_runs.is_empty() {
        return Err(AppError::input(
            "plan_only applies to cut_classes, not merge_runs",
        ));
    }
    if spec.derivative_slot.is_some() || !spec.derivative_slots.is_empty() || spec.two_pass {
        return Err(AppError::input(
            "cut_classes / merge_runs do not support derivative closures",
        ));
    }
    let arity = family.denominator_count();
    let top = request_top(spec, arity)?;
    let symmetric = match spec.router.as_deref() {
        Some("orbit") => true,
        Some("identity") => false,
        _ => {
            return Err(AppError::input(
                "cut_classes / merge_runs need router \"orbit\" or \"identity\"",
            ));
        }
    };
    let clock = Instant::now();
    let zero = IdentityRouter::new(&family).map_err(engine("zero sectors"))?;
    let (actions, group_order) = if symmetric {
        let orbit = OrbitRouter::new(family.clone(), top, &[]).map_err(engine("orbit router"))?;
        (orbit.group_actions(), orbit.group_order())
    } else {
        (vec![(0..arity).collect::<Vec<usize>>()], 1)
    };
    let image = |action: &[usize], bits: u64| -> u64 {
        (0..arity)
            .filter(|&s| bits >> s & 1 == 1)
            .map(|s| 1u64 << action[s])
            .sum()
    };
    // Regions: from the classes (orbits of the cuts) or from the runs' own reports.
    let mut classes: Vec<(Vec<usize>, Vec<u64>)> = Vec::new();
    let mut duplicates = Vec::new();
    let mut regions: Vec<Option<Vec<u64>>> = Vec::new();
    if !spec.cut_classes.is_empty() {
        for (bits, lines) in cut_bits(&spec.cut_classes, arity)?
            .into_iter()
            .zip(&spec.cut_classes)
        {
            if bits & !top != 0 {
                return Err(AppError::input(format!(
                    "cut class {lines:?} is not inside the top sector"
                )));
            }
            let mut orbit: Vec<u64> = actions.iter().map(|a| image(a, bits)).collect();
            orbit.sort_unstable();
            orbit.dedup();
            let minimal: Vec<u64> = orbit
                .iter()
                .copied()
                .filter(|&c| !orbit.iter().any(|&o| o != c && o & !c == 0))
                .collect();
            if let Some(position) = classes.iter().position(|(_, seen)| *seen == minimal) {
                duplicates.push(json!({"cut": lines, "same_class_as": classes[position].0}));
                continue;
            }
            regions.push(Some(minimal.clone()));
            classes.push((lines.clone(), minimal));
        }
    } else {
        let mut basis_seen: Option<Value> = None;
        for dir in &spec.merge_runs {
            let report = read_json(&dir.join("report.json"))?;
            let other = &report["region"];
            let kind = other["router"].as_str().unwrap_or_default();
            let wanted = if symmetric { "orbit" } else { "identity" };
            if kind != wanted && kind != "uncut" {
                return Err(AppError::input(format!(
                    "merge_runs: {} used router {kind:?}, the merge is for {wanted:?}",
                    dir.display()
                )));
            }
            if report["family"]["fingerprint"] != json!(family.fingerprint()) {
                return Err(AppError::input(format!(
                    "merge_runs: {} is a run of another family",
                    dir.display()
                )));
            }
            if other["group_order"] != json!(group_order) && kind != "uncut" {
                return Err(AppError::input(format!(
                    "merge_runs: {} used a symmetry group of order {}, this family's has {group_order}",
                    dir.display(),
                    other["group_order"]
                )));
            }
            if report["status"] != "modular-only" && report["status"] != "ok" {
                return Err(AppError::input(format!(
                    "merge_runs: {} has status {} (not finished)",
                    dir.display(),
                    report["status"]
                )));
            }
            let theirs = other.get("basis_cuts").cloned().unwrap_or(json!([]));
            match &basis_seen {
                None => basis_seen = Some(theirs),
                Some(seen) if *seen != theirs => {
                    return Err(AppError::input(format!(
                        "merge_runs: {} used other basis cuts ({theirs}) than the first run ({seen}); runs of different \
                         bases do not merge",
                        dir.display()
                    )));
                }
                _ => {}
            }
            regions.push(sector_merge::region_of(other, dir)?);
        }
    }
    let (reachable, uncovered) = coverage(&spec.targets, arity, &actions, &zero, &regions)?;
    // Report uncovered sectors by orbit representative (the lowest image).
    let mut undetermined: Vec<u64> = uncovered
        .iter()
        .map(|&bits| actions.iter().map(|a| image(a, bits)).min().unwrap_or(bits))
        .collect();
    undetermined.sort_unstable();
    undetermined.dedup();
    let undetermined_lines: Vec<Vec<usize>> =
        undetermined.iter().map(|&b| bits_lines(b, arity)).collect();
    out.set(
        "spanning",
        json!({"reachable_sectors": reachable, "uncovered_sectors": uncovered.len(),
               "uncovered_orbits": undetermined_lines, "group_order": group_order,
               "seconds": clock.elapsed().as_secs_f64()}),
    );
    out.write()?;
    if !uncovered.is_empty() && !spec.allow_incomplete {
        return Err(AppError::input(format!(
            "the cut set does not span: {} reachable non-zero sector(s) in {} orbit(s) lie in no region, e.g. {:?}; \
             their masters would be undetermined (add cut classes inside them, or set allow_incomplete)",
            uncovered.len(),
            undetermined_lines.len(),
            &undetermined_lines[..undetermined_lines.len().min(8)]
        )));
    }
    // Runs.
    let mut dirs: Vec<PathBuf> = spec.merge_runs.clone();
    let mut class_log = Vec::new();
    for (index, (lines, orbit)) in classes.iter().enumerate() {
        let mut sub = spec.clone();
        sub.cut_classes = Vec::new();
        sub.merge_runs = Vec::new();
        sub.cut_lines = lines.clone();
        sub.out_dir = spec.out_dir.join(format!("class-{index}"));
        sub.checkpoint_dir = spec
            .checkpoint_dir
            .as_ref()
            .map(|dir| dir.join(format!("class-{index}")));
        let started = Instant::now();
        let outcome = run::<N>(&sub, family.clone())?;
        if spec.plan_only {
            class_log.push(json!({
                "cut": lines, "orbit": orbit.iter().map(|&c| bits_lines(c, arity)).collect::<Vec<_>>(),
                "dir": sub.out_dir, "seconds": started.elapsed().as_secs_f64(),
                "plan": outcome.report["plan"].clone(),
            }));
            out.set("classes", json!(class_log));
            out.set("duplicate_classes", json!(duplicates));
            out.write()?;
            continue;
        }
        if outcome.status != "modular-only" && outcome.status != "ok" {
            return Err(AppError::execution(format!(
                "cut class {lines:?}: status {}",
                outcome.status
            )));
        }
        class_log.push(json!({
            "cut": lines, "orbit": orbit.iter().map(|&c| bits_lines(c, arity)).collect::<Vec<_>>(),
            "dir": sub.out_dir, "seconds": started.elapsed().as_secs_f64(),
            "masters": outcome.report["modular"]["masters"].as_array().map_or(0, Vec::len),
            "seeds": outcome.report["modular"]["seeds"].clone(),
        }));
        out.set("classes", json!(class_log));
        out.set("duplicate_classes", json!(duplicates));
        out.write()?;
        dirs.push(sub.out_dir);
    }
    if spec.plan_only {
        out.set("status", json!("plan-only"));
        out.write()?;
        return Ok(SectorBoxReduceOutcome {
            report: Value::Object(out.fields.clone()),
            status: "plan-only",
        });
    }
    // Merge.
    let mut merged_files = Vec::new();
    let mut summary = Vec::new();
    for index in 0..spec.explicit_points.len() {
        let tables: Vec<sector_merge::RunTable> = dirs
            .iter()
            .map(|dir| sector_merge::read_run_table(dir, index))
            .collect::<Result<_, _>>()?;
        let merged = sector_merge::merge_point(&tables, &spec.targets, &undetermined_lines)?;
        let file = spec.out_dir.join(format!("explicit-{index}.json"));
        write_atomic(&file, merged.to_string().as_bytes())?;
        summary.push(
            json!({"file": file, "masters": merged["masters"].as_array().map_or(0, Vec::len),
            "complete": merged["complete"], "spanning": merged["spanning"]}),
        );
        merged_files.push(file);
    }
    // solve-t266: a merge is never complete: its exactness depends on relation clusters the engine does not check.
    out.set(
        "merge",
        json!({"runs": dirs, "points": summary, "complete": false,
        "spanning": undetermined_lines.is_empty(), "exactness": UNVERIFIED_CUTS_EXACTNESS,
        "undetermined_sectors": undetermined_lines}),
    );
    out.set("status", json!("modular-only"));
    out.write()?;
    Ok(SectorBoxReduceOutcome {
        report: Value::Object(out.fields.clone()),
        status: "modular-only",
    })
}

/// solve-t266: `(rows built modulo the prime at the point, reference elimination)` of the explicit points.
fn explicit_mode(spec: &SectorBoxReduceSpec) -> Result<(bool, bool), AppError> {
    let zp_rows = match spec.explicit_rows.as_deref() {
        None | Some("zp") => true,
        Some("exact") => false,
        Some(other) => {
            return Err(AppError::input(format!(
                "unknown explicit_rows {other:?} (zp, exact)"
            )));
        }
    };
    let reference = spec.explicit_reference.unwrap_or(true);
    if !zp_rows && !reference {
        return Err(AppError::input(
            "explicit_reference = false applies to explicit_rows = \"zp\" (the exact path always runs the reference)",
        ));
    }
    Ok((zp_rows, reference))
}

fn run_phases<const N: usize>(
    spec: &SectorBoxReduceSpec,
    family: Arc<IntegralFamily>,
    out: &mut Report,
) -> Result<SectorBoxReduceOutcome, AppError> {
    // Refuse a bad explicit-point mode before the modular phase.
    explicit_mode(spec)?;
    let arity = family.denominator_count();

    let targets: Vec<[i16; N]> = spec
        .targets
        .iter()
        .map(|t| powers::<N>(t, arity))
        .collect::<Result<_, _>>()?;
    let preferred: Vec<[i16; N]> = spec
        .preferred
        .iter()
        .map(|t| powers::<N>(t, arity))
        .collect::<Result<_, _>>()?;
    let mut expected = BTreeMap::new();
    for (class, count) in &spec.expected {
        let id = class
            .parse::<u64>()
            .map_err(|_| AppError::input(format!("expected class {class:?} is not a sector id")))?;
        expected.insert(id, *count);
    }
    let mut derivative_slots: Vec<usize> = spec.derivative_slot.into_iter().collect();
    for &slot in &spec.derivative_slots {
        if !derivative_slots.contains(&slot) {
            derivative_slots.push(slot);
        }
    }
    for &slot in &derivative_slots {
        if slot >= arity {
            return Err(AppError::input(format!(
                "derivative_slot {slot} is not a slot of the {arity}-denominator family"
            )));
        }
    }
    // Parameters: the dimension takes the values of `d_list`, `fixed` the
    // others, and exactly one stays free.
    let context = family.coefficient_context();
    let names = context.parameter_names().to_vec();
    let dimension = names
        .iter()
        .find(|name| context.parameter(name).as_ref() == Some(family.dimension()))
        .cloned()
        .ok_or_else(|| AppError::input("the family dimension must be a parameter of its own"))?;
    let mut fixed_rest = Vec::new();
    for (name, value) in &spec.fixed {
        if !names.contains(name) || *name == dimension {
            return Err(AppError::input(format!(
                "fixed parameter {name:?} is not a free family parameter"
            )));
        }
        fixed_rest.push((name.clone(), parse_rational(value)?));
    }
    let free: Vec<&String> = names
        .iter()
        .filter(|name| **name != dimension && !spec.fixed.contains_key(*name))
        .collect();
    match (&spec.free, free.as_slice()) {
        _ if spec.modular_only || spec.plan_only => {}
        (Some(wanted), [only]) if wanted == *only => {}
        (None, [_]) => {}
        _ => {
            return Err(AppError::input(format!(
                "exactly one parameter must stay free (requested {:?}, left free {free:?})",
                spec.free
            )));
        }
    }
    // Each value by its canonical spelling (it names the file), and once:
    // `1/2` and `2/4` are one value.
    let mut d_values: Vec<(String, Rational)> = Vec::with_capacity(spec.d_list.len());
    for text in &spec.d_list {
        let value = parse_rational(text)?;
        if d_values.iter().any(|(_, seen)| *seen == value) {
            return Err(AppError::input(format!(
                "d_list gives the value {value} twice ({text:?})"
            )));
        }
        d_values.push((value.to_string(), value));
    }
    let top = spec
        .top_sector
        .unwrap_or_else(|| sector_id(&targets[0][..arity]));
    if top >= 1u64 << arity {
        return Err(AppError::input(format!(
            "top_sector {top} is not a sector of the family"
        )));
    }
    // The orbit router knows only the subsectors of the top sector and treats every other sector as zero, so a target
    // outside it would silently reduce to zero (with `complete: true`).
    if spec.router.as_deref() == Some("orbit")
        && let Some(target) = targets
            .iter()
            .find(|target| sector_id(&target[..arity]) & !top != 0)
    {
        return Err(AppError::input(format!(
            "router \"orbit\": target {:?} is not inside the top sector {top} (it would reduce to zero); set top_sector to a \
sector that contains every target",
            &target[..arity]
        )));
    }

    // Router.
    let clock = Instant::now();
    if std::env::var_os("RUSTRED_SB_PROGRESS").is_some() {
        eprintln!(
            "[sector-box] router {:?}: start",
            spec.router.as_deref().unwrap_or("census-top")
        );
    }
    let census_mask: [bool; N] = std::array::from_fn(|slot| top >> slot & 1 == 1);
    let census = |all: bool| -> Result<Arc<CensusRouter>, AppError> {
        let mask = if all { [true; N] } else { census_mask };
        Ok(Arc::new(
            CensusRouter::discover(family.clone(), &mask).map_err(engine("census"))?,
        ))
    };
    if !spec.cut_lines.is_empty() && !spec.cut_generators.is_empty() {
        return Err(AppError::input(
            "cut_lines and cut_generators are exclusive",
        ));
    }
    let generator_lists: Vec<Vec<usize>> = if spec.cut_lines.is_empty() {
        spec.cut_generators.clone()
    } else {
        vec![spec.cut_lines.clone()]
    };
    if spec.cut_symmetry {
        return Err(AppError::input(CUT_SYMMETRY_WITHDRAWN));
    }
    let generators = cut_bits(&generator_lists, arity)?;
    if !generators.is_empty() && !generators.iter().any(|&g| g & !top == 0) {
        return Err(AppError::input(
            "the top sector must contain every line of at least one cut generator",
        ));
    }
    // What this run determines: the region block travels with every output file, so a cut table is never read as a
    // complete reduction (absence of a master outside the region is "not determined", not zero).
    let region: Value;
    if (spec.symmetry_max_rank.is_some() || spec.automorphism_max_rank.is_some())
        && spec.router.as_deref() != Some("orbit")
    {
        return Err(AppError::input(
            "symmetry_max_rank / automorphism_max_rank need router \"orbit\"",
        ));
    }
    let router: Arc<dyn SectorRouter<N>> = match spec.router.as_deref() {
        Some("orbit") => {
            let basis = cut_bits(&spec.basis_cuts, arity)?;
            if spec.symmetry_max_rank.is_some() && spec.route_rows == Some(false) {
                return Err(AppError::input(
                    "symmetry_max_rank needs route rows (route_rows true, the orbit default)",
                ));
            }
            let orbit = Arc::new(
                OrbitRouter::with_basis(family.clone(), top, &generators, &basis)
                    .map_err(engine("orbit router"))?
                    .with_max_rank(spec.symmetry_max_rank)
                    .with_max_automorphism_rank(spec.automorphism_max_rank),
            );
            region = with_basis_block(
                region_block(
                    "orbit",
                    orbit.region_cuts().map(<[u64]>::to_vec),
                    orbit.group_order(),
                    arity,
                ),
                &spec.basis_cuts,
                orbit.basis_classes(),
            );
            orbit
        }
        _ if !spec.basis_cuts.is_empty() => {
            return Err(AppError::input("basis_cuts need router \"orbit\""));
        }
        _ if generators.is_empty() => {
            region = region_block("uncut", None, 1, arity);
            match spec.router.as_deref() {
                None | Some("census-top") => census(false)?,
                Some("census") => census(true)?,
                Some("identity") => IdentityRouter::shared(&family).map_err(engine("router"))?,
                Some(other) => return Err(AppError::input(format!("unknown router {other:?}"))),
            }
        }
        Some("identity") => {
            let inner = IdentityRouter::shared(&family).map_err(engine("router"))?;
            let mut hasher = blake3::Hasher::new();
            if generators.len() == 1 {
                // unchanged v1 fingerprint for a single cut (checkpoints of cut_lines runs stay valid)
                hasher.update(b"rustred-sector-box-cut-router-v1\0");
                hasher.update(&<IdentityRouter as SectorRouter<N>>::fingerprint(&inner));
                hasher.update(&generators[0].to_le_bytes());
            } else {
                let mut sorted = generators.clone();
                sorted.sort_unstable();
                sorted.dedup();
                hasher.update(b"rustred-sector-box-cut-router-v2\0");
                hasher.update(&<IdentityRouter as SectorRouter<N>>::fingerprint(&inner));
                hasher.update(&(sorted.len() as u64).to_le_bytes());
                for g in &sorted {
                    hasher.update(&g.to_le_bytes());
                }
            }
            region = region_block("identity", Some(generators.clone()), 1, arity);
            Arc::new(CutRouter {
                inner,
                generators: generators.clone(),
                fingerprint: *hasher.finalize().as_bytes(),
            })
        }
        None | Some("census-top") | Some("census") => {
            return Err(AppError::input(
                "cut_lines / cut_generators need router \"orbit\" (cut region closed under the family's automorphism group) \
                 or \"identity\" (no symmetry): census class maps do not map a cut region onto itself",
            ));
        }
        Some(other) => return Err(AppError::input(format!("unknown router {other:?}"))),
    };
    out.set("region", region.clone());
    if std::env::var_os("RUSTRED_SB_PROGRESS").is_some() {
        eprintln!(
            "[sector-box] router ready after {:.1} s",
            clock.elapsed().as_secs_f64()
        );
    }
    if let Some(path) = std::env::var_os("RUSTRED_SB_ROUTE_BENCH") {
        route_bench::<N>(router.as_ref(), std::path::Path::new(&path), arity)?;
    }
    let router_fingerprint: String = router
        .fingerprint()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let family_block = json!({"name": family.name(), "arity": arity,
        "fingerprint": family.fingerprint(), "router_fingerprint": router_fingerprint});
    out.set("family", family_block.clone());
    out.set("census_seconds", json!(clock.elapsed().as_secs_f64()));
    // A preferred integral must route onto one integral of its representative
    // sector; one with a multi-term route is demanded as a target only.
    let (mut kept, mut demand_only) = (Vec::new(), Vec::new());
    for integral in &preferred {
        match router.route(integral) {
            Ok(route) if route.len() <= 1 => kept.push(*integral),
            Ok(route) => demand_only
                .push(json!({"integral": &integral[..arity], "route_terms": route.len()})),
            Err(error) => {
                return Err(AppError::input(format!(
                    "preferred {:?}: {error}",
                    &integral[..arity]
                )));
            }
        }
    }
    out.set("preferred_dropped", json!(demand_only));
    let options = box_options(spec, top, &expected)?;

    // Checkpoint binding: everything that determines the modular phase.
    let mut binding = serde_json::to_value(spec).map_err(|e| AppError::execution(e.to_string()))?;
    if let Value::Object(map) = &mut binding {
        for key in [
            "out_dir",
            "d_list",
            "fixed",
            "free",
            "workers",
            "max_primes",
            "ff_bunch",
            "ff_seed",
            "certificate_prime",
            "exact_certificate",
            "checkpoint_dir",
            "round_state_dir",
            "limits",
            "modular_only",
            "family",
        ] {
            map.remove(key);
        }
        map.insert("family_block".into(), family_block.clone());
    }
    let binding = blake3::hash(binding.to_string().as_bytes())
        .to_hex()
        .to_string();
    let checkpoint = spec.checkpoint_dir.clone();
    if let Some(dir) = &checkpoint {
        std::fs::create_dir_all(dir)
            .map_err(|e| AppError::input(format!("cannot create {}: {e}", dir.display())))?;
    }
    // solve-rank (gate 2, R6): a checkpoint that exists but is not restored is recomputed and overwritten; say why.
    let restored = checkpoint.as_ref().and_then(|dir| {
        let path = dir.join("modular.json");
        let bytes = std::fs::read(&path).ok()?;
        let attempt = || -> Result<_, String> {
            let saved: Value = serde_json::from_slice(&bytes).map_err(|e| format!("modular.json unreadable: {e}"))?;
            if saved["schema"] != CHECKPOINT_SCHEMA {
                return Err(format!("schema {} is not {CHECKPOINT_SCHEMA}", saved["schema"]));
            }
            if saved["binding"] != binding.as_str() {
                return Err("its binding differs from this request's (a field that determines the modular phase, or a default \
                            of one, changed)"
                    .to_string());
            }
            let session_bytes =
                std::fs::read(dir.join("session.bin")).map_err(|e| format!("session.bin unreadable: {e}"))?;
            let session = BoxLaportaSession::<N>::from_native_bytes(
                &session_bytes,
                family.clone(),
                router.clone(),
                options.clone(),
            )
            .map_err(|e| format!("session.bin refused: {e}"))?;
            let final_targets: Vec<[i16; N]> = saved["final_targets"]
                .as_array()
                .ok_or("final_targets missing")?
                .iter()
                .map(|t| {
                    let values: Vec<i64> = serde_json::from_value(t.clone()).map_err(|e| e.to_string())?;
                    powers::<N>(&values, arity).map_err(|e| e.to_string())
                })
                .collect::<Result<_, String>>()?;
            Ok((session, final_targets, saved["modular"].clone()))
        };
        match attempt() {
            Ok(restored) => Some(restored),
            Err(reason) => {
                eprintln!(
                    "[sector-box] checkpoint {} not restored ({reason}): the modular phase is recomputed and the checkpoint \
                     overwritten",
                    dir.display()
                );
                None
            }
        }
    });
    out.set("restored_from_checkpoint", json!(restored.is_some()));
    let (mut session, final_targets, modular) = match restored {
        Some(restored) => restored,
        None => {
            let mut session = BoxLaportaSession::<N>::new(
                family.clone(),
                &CutConstraint::none(arity).map_err(|e| AppError::input(e.to_string()))?,
                router.clone(),
                options.clone(),
            )
            .map_err(|e| AppError::input(format!("options: {e}")))?;
            let clock = Instant::now();
            let mut pass_one = None;
            let (phase_targets, phase_preferred) = if spec.two_pass {
                if derivative_slots.is_empty() {
                    return Err(AppError::input("two_pass needs derivative_slot(s)"));
                }
                let first = match session.extend(&targets, &kept) {
                    Ok(report) => report,
                    Err(SolverError::MasterCheck(message)) => {
                        out.set("status", json!("master-check-failed"));
                        out.set("error", json!(message));
                        out.write()?;
                        return Ok(SectorBoxReduceOutcome {
                            report: Value::Object(out.fields.clone()),
                            status: "master-check-failed",
                        });
                    }
                    Err(other) => return Err(engine("two-pass pass 1")(other)),
                };
                let second_targets = two_pass_targets(
                    &targets,
                    &first.masters,
                    &derivative_slots,
                    arity,
                    spec.two_pass_variants,
                );
                let mut second_preferred = kept.clone();
                for master in &first.masters {
                    if !second_preferred.contains(master) {
                        second_preferred.push(*master);
                    }
                }
                pass_one = Some(json!({"masters": first.masters.len(), "seeds": first.seeds,
                    "seconds": clock.elapsed().as_secs_f64(), "pass2_targets": second_targets.len()}));
                session = BoxLaportaSession::<N>::new(
                    family.clone(),
                    &CutConstraint::none(arity).map_err(|e| AppError::input(e.to_string()))?,
                    router.clone(),
                    BoxOptions {
                        rebuild_rounds: true,
                        ..options.clone()
                    },
                )
                .map_err(|e| AppError::input(format!("options: {e}")))?;
                (second_targets, second_preferred)
            } else {
                (targets.clone(), kept.clone())
            };
            if spec.initial_growth.is_some() && spec.resume_state.is_some() {
                return Err(AppError::input(
                    "initial_growth and resume_state are exclusive (a round state has its growth)",
                ));
            }
            if spec.two_pass && (spec.initial_growth.is_some() || spec.resume_state.is_some()) {
                return Err(AppError::input(
                    "initial_growth and resume_state are not supported with two_pass",
                ));
            }
            if let Some(path) = &spec.initial_growth {
                session.set_growth(read_growth(&read_json(path)?)?);
            }
            if let Some(path) = &spec.resume_state {
                let state = read_json(path)?;
                let masters = state["masters"]
                    .as_array()
                    .ok_or_else(|| AppError::input("resume_state: no masters list"))?
                    .iter()
                    .map(|master| {
                        let values: Vec<i64> = serde_json::from_value(master.clone())
                            .map_err(|e| AppError::input(format!("resume_state: {e}")))?;
                        powers::<N>(&values, arity)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                session.set_growth(read_growth(&state["growth"])?);
                session
                    .resume_from(masters)
                    .map_err(|e| AppError::input(format!("resume_state: {e}")))?;
            }
            if spec.plan_only {
                if spec.two_pass || spec.resume_state.is_some() {
                    return Err(AppError::input(
                        "plan_only is not supported with two_pass or resume_state",
                    ));
                }
                let closure_targets = spec
                    .plan_closure_targets
                    .iter()
                    .map(|values| powers::<N>(values, arity))
                    .collect::<Result<Vec<_>, _>>()?;
                let plan = session
                    .plan(&targets, &kept, &closure_targets)
                    .map_err(engine("plan"))?;
                out.set(
                    "plan",
                    json!({
                        "seeds": plan.seeds,
                        "first_round_seeds": plan.first_round_seeds,
                        "closure_demand": plan.closure_demand,
                        "closure_inside": plan.closure_inside,
                        "sectors": plan.sectors,
                        "by_lines": plan.by_lines,
                        "seconds": clock.elapsed().as_secs_f64(),
                    }),
                );
                out.set("status", json!("plan-only"));
                out.write()?;
                return Ok(SectorBoxReduceOutcome {
                    report: Value::Object(out.fields.clone()),
                    status: "plan-only",
                });
            }
            if let Some(dir) = &spec.round_state_dir {
                std::fs::create_dir_all(dir).map_err(|e| {
                    AppError::execution(format!("cannot create {}: {e}", dir.display()))
                })?;
                let dir = dir.clone();
                let mut sequence = 0usize;
                session.set_round_hook(move |round, masters, growth| {
                    sequence += 1;
                    let state = json!({
                        "schema": "rustred.sector-box-round-state.v1",
                        "sequence": sequence,
                        "round": round,
                        "masters": masters.iter().map(|master| master.to_vec()).collect::<Vec<_>>(),
                        "growth": growth.iter().map(|(bits, (dots, s))| json!([bits, [dots, s]])).collect::<Vec<_>>(),
                    });
                    let path = dir.join(format!("round-{sequence}.json"));
                    if let Err(error) = write_atomic(&path, state.to_string().as_bytes()) {
                        eprintln!("[sector-box] round state: {error}");
                    }
                });
            }
            if std::env::var_os("RUSTRED_SB_PROGRESS").is_some() {
                let started = Instant::now();
                session.set_progress(move |line| {
                    eprintln!(
                        "[sector-box {:9.1}s] {line}",
                        started.elapsed().as_secs_f64()
                    );
                });
            }
            if !spec.explicit_seeds.is_empty() || spec.explicit_seeds_file.is_some() {
                let mut seeds: Vec<[i16; N]> = spec
                    .explicit_seeds
                    .iter()
                    .map(|values| powers::<N>(values, arity))
                    .collect::<Result<Vec<_>, _>>()?;
                if let Some(path) = &spec.explicit_seeds_file {
                    let text = std::fs::read_to_string(path).map_err(|e| {
                        AppError::input(format!("explicit_seeds_file {}: {e}", path.display()))
                    })?;
                    let lists: Vec<Vec<i64>> = match serde_json::from_str::<Vec<Vec<i64>>>(&text) {
                        Ok(lists) => lists,
                        Err(_) => text
                            .lines()
                            .filter(|line| !line.trim().is_empty())
                            .map(serde_json::from_str::<Vec<i64>>)
                            .collect::<Result<_, _>>()
                            .map_err(|e| {
                                AppError::input(format!(
                                    "explicit_seeds_file {}: {e}",
                                    path.display()
                                ))
                            })?,
                    };
                    for values in &lists {
                        seeds.push(powers::<N>(values, arity)?);
                    }
                }
                let clock = Instant::now();
                let added = session
                    .add_explicit_seeds(&seeds)
                    .map_err(engine("explicit seeds"))?;
                out.set(
                    "explicit_seeds",
                    json!({"given": seeds.len(), "queued": added, "seconds": clock.elapsed().as_secs_f64()}),
                );
            }
            let (report, final_targets, closure) = match modular_phase(
                &mut session,
                &phase_targets,
                &phase_preferred,
                &derivative_slots,
                spec.closure_rounds.unwrap_or(8),
            ) {
                Ok(phase) => phase,
                Err(PhaseError::MasterCheck(message)) => {
                    out.set("status", json!("master-check-failed"));
                    out.set("error", json!(message));
                    out.write()?;
                    return Ok(SectorBoxReduceOutcome {
                        report: Value::Object(out.fields.clone()),
                        status: "master-check-failed",
                    });
                }
                Err(PhaseError::Other(error)) => return Err(error),
            };
            let mut modular = modular_json(&report, clock.elapsed().as_secs_f64());
            // solve-rank (gate 2, R5): kira-box growth judges a sector by its expected count, else by its Lee-Pomeransky count;
            // with lp_gate false a sector with masters and no expected count can never grow: say which.
            let kira_growth = matches!(spec.seeding, Some(SeedingSpec::KiraBox { max_growth, .. }) if max_growth > 0);
            if kira_growth && !spec.lp_gate.unwrap_or(true) {
                let uncounted: BTreeSet<u64> = report
                    .masters
                    .iter()
                    .map(|master| {
                        master[..arity]
                            .iter()
                            .enumerate()
                            .filter(|(_, p)| **p > 0)
                            .map(|(slot, _)| 1u64 << slot)
                            .sum::<u64>()
                    })
                    .filter(|bits| !expected.contains_key(bits))
                    .collect();
                if !uncounted.is_empty() {
                    eprintln!(
                        "[sector-box] warning: kira-box growth cannot judge {} sector(s) with masters but no expected count \
                         (lp_gate false): they never grow; see modular.growth_uncounted_sectors",
                        uncounted.len()
                    );
                }
                modular["growth_uncounted_sectors"] = json!(uncounted);
            }
            if !spec.explicit_seeds.is_empty() || spec.explicit_seeds_file.is_some() {
                modular["explicit_seeds_skipped"] = json!(session.explicit_skipped());
            }
            modular["closure"] = json!(closure);
            if let Some(first) = pass_one {
                modular["two_pass"] = first;
            }
            if spec.report_supports {
                let mut text = String::new();
                for (target, support) in &report.supports {
                    let line = json!({"target": target[..arity].to_vec(),
                        "support": support.iter().map(|m| m[..arity].to_vec()).collect::<Vec<_>>()});
                    text.push_str(&line.to_string());
                    text.push('\n');
                }
                write_atomic(&spec.out_dir.join("supports.jsonl"), text.as_bytes())?;
            }
            if let Some(dir) = &checkpoint {
                let bytes = session.to_native_bytes().map_err(engine("checkpoint"))?;
                write_atomic(&dir.join("session.bin"), &bytes)?;
                let saved = json!({"schema": CHECKPOINT_SCHEMA, "binding": binding,
                    "final_targets": final_targets.iter().map(|t| t[..arity].to_vec()).collect::<Vec<_>>(),
                    "modular": modular});
                write_atomic(&dir.join("modular.json"), saved.to_string().as_bytes())?;
            }
            (session, final_targets, modular)
        }
    };
    out.set("targets", json!(final_targets.len()));
    // Targets that are zero under this run's router (a zero sector, or a sector outside the cut region): their
    // coefficients on the masters of the region are true zeros.
    let mut zero_by_region = Vec::new();
    for target in &final_targets {
        if router.route(target).map_err(engine("route"))?.is_empty() {
            zero_by_region.push(target[..arity].to_vec());
        }
    }
    out.set("zero_targets", json!(zero_by_region));
    out.set("modular", modular);
    if !spec.explicit_points.is_empty() {
        let (zp_rows, reference) = explicit_mode(spec)?;
        if spec.modular_only && spec.release_modular.unwrap_or(true) {
            let clock = Instant::now();
            session.release_modular();
            out.set(
                "released_modular_seconds",
                json!(clock.elapsed().as_secs_f64()),
            );
        }
        out.set("explicit_rows", json!(if zp_rows { "zp" } else { "exact" }));
        out.set("explicit_reference", json!(reference));
        let mut summaries = Vec::new();
        for (i, point) in spec.explicit_points.iter().enumerate() {
            let clock = Instant::now();
            let mut values = Vec::new();
            for (name, text) in &point.values {
                values.push((name.clone(), parse_rational(text)?));
            }
            let sample = ExplicitSample {
                prime: point.prime.unwrap_or(DEFAULT_PRIME),
                point: values,
            };
            let table = if zp_rows {
                session.probe_explicit_zp(&final_targets, &sample, reference)
            } else {
                session.probe_explicit(&final_targets, &sample)
            }
            .map_err(engine("explicit point"))?;
            let rules: Vec<Value> = table
                .targets
                .iter()
                .zip(&table.values)
                .map(|(t, row)| {
                    json!({"target": t[..arity].to_vec(), "terms": table.masters.iter().zip(row)
                        .filter(|(_, v)| **v != 0)
                        .map(|(m, v)| json!([m[..arity].to_vec(), v.to_string()])).collect::<Vec<_>>()})
                })
                .collect();
            let file = spec.out_dir.join(format!("explicit-{i}.json"));
            let body = json!({"schema": "rustred.sector-box-explicit.v1", "prime": sample.prime.to_string(),
                "point": point.values, "masters": table.masters.iter().map(|m| m[..arity].to_vec()).collect::<Vec<_>>(),
                "rules": rules, "region": region, "complete": region["complete"],
                "zero_targets": zero_by_region});
            write_atomic(&file, body.to_string().as_bytes())?;
            summaries.push(
                json!({"file": file, "prime": sample.prime.to_string(), "point": point.values,
                "seconds": clock.elapsed().as_secs_f64()}),
            );
        }
        out.set("explicit", json!(summaries));
    }
    if spec.modular_only {
        out.set("status", json!("modular-only"));
        out.write()?;
        return Ok(SectorBoxReduceOutcome {
            report: Value::Object(out.fields.clone()),
            status: "modular-only",
        });
    }
    out.write()?;

    // Finite-field lane, one solution per dimension value.
    let mut ff = FfOptions::default();
    if let Some(bunch) = spec.ff_bunch {
        ff.bunch = bunch;
    }
    if let Some(max_primes) = spec.max_primes {
        ff.max_primes = max_primes;
    }
    if let Some(seed) = spec.ff_seed {
        ff.seed = seed;
    }
    if let Some(dir) = &checkpoint {
        let probes = dir.join("ff-probes");
        std::fs::create_dir_all(&probes)
            .map_err(|e| AppError::input(format!("cannot create {}: {e}", probes.display())))?;
        ff.checkpoint_dir = Some(probes);
    }
    let certificate_prime = spec.certificate_prime.unwrap_or(DEFAULT_CERTIFICATE_PRIME);
    let mut per_d = Vec::new();
    let mut status = "ok";
    for (value, d_value) in &d_values {
        let clock = Instant::now();
        let mut fixed = vec![(dimension.clone(), d_value.clone())];
        fixed.extend(fixed_rest.iter().cloned());
        let solution = session
            .materialize_ff(&final_targets, &fixed, &ff)
            .map_err(engine(&format!(
                "finite-field lane at {dimension} = {value}"
            )))?;
        let reconstruction = &solution.report.reconstruction;
        let primes: Vec<u64> = reconstruction.primes.iter().map(|p| p.prime).collect();
        let verification: Vec<u64> = reconstruction
            .verifications
            .iter()
            .map(|v| v.prime)
            .collect();
        if let Some(prime) = verification.iter().find(|prime| primes.contains(prime)) {
            return Err(AppError::execution(format!(
                "verification prime {prime} is also a reconstruction prime"
            )));
        }
        let ff_seconds = clock.elapsed().as_secs_f64();
        // The certificate prime must be independent of the solution. The
        // certificates that pass are written into the solution file.
        let mut passed = Vec::new();
        let certificate = if primes.contains(&certificate_prime)
            || verification.contains(&certificate_prime)
        {
            json!({"prime": certificate_prime, "ok": false, "verdict": "no-verdict",
                   "detail": "the certificate prime is a reconstruction or verification prime of this solution"})
        } else {
            let clock = Instant::now();
            let result = session.certify(&solution, Some(certificate_prime), 0x5345_4354);
            let entry = json!({"prime": certificate_prime, "ok": result.is_ok(),
                   "verdict": verdict(&result),
                   "seconds": clock.elapsed().as_secs_f64(), "detail": format!("{result:?}")});
            passed.extend(result.ok());
            entry
        };
        let mut ok = certificate["ok"] == true;
        let mut certificates = json!({"probabilistic": certificate});
        if spec.exact_certificate {
            let clock = Instant::now();
            let result = session.certify(&solution, None, 0);
            ok &= result.is_ok();
            certificates["exact"] = json!({"ok": result.is_ok(), "verdict": verdict(&result),
                "seconds": clock.elapsed().as_secs_f64(), "detail": format!("{result:?}")});
            passed.extend(result.ok());
        }
        let mut extra = json!({"producer": "rustred sector-box-reduce", "d_fixed": value});
        // solve-rank (gate 2, R2): a cut run's solution carries its region block (complete false, exactness) like the report.
        if region["complete"] != json!(true) {
            extra["region"] = region.clone();
        }
        let text = solution
            .to_harness_json(&session.harness_family(), &extra, &passed)
            .map_err(engine(&format!("solution file at {dimension} = {value}")))?;
        // Only a certified solution takes the name consumers read; one whose
        // certificates did not all pass is kept for diagnosis under another
        // name and never replaces an existing `solution-<d>.json`. A
        // certified solution supersedes a rejected one of the same value: the
        // stale `.rejected` file is removed, so the directory holds the
        // latest verdict for every value.
        let name = if ok {
            solution_file_name(value)
        } else {
            status = "certificate-failed";
            rejected_file_name(value)
        };
        write_atomic(&spec.out_dir.join(&name), text.as_bytes())?;
        if ok {
            let stale = spec.out_dir.join(rejected_file_name(value));
            match std::fs::remove_file(&stale) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(AppError::execution(format!(
                        "cannot remove {}: {error}",
                        stale.display()
                    )));
                }
                _ => {}
            }
        }
        per_d.push(json!({
            "d": value, "file": name, "blake3": blake3::hash(text.as_bytes()).to_hex().to_string(),
            "ff_seconds": ff_seconds, "free": solution.free,
            "entries": solution.report.entries, "nonzero": solution.report.nonzero_entries,
            "max_degrees": [reconstruction.max_numerator_degree, reconstruction.max_denominator_degree],
            "resumed_probes": solution.report.resumed_probes,
            "reconstruction_primes": primes, "verification_primes": verification,
            "selected_hash": solution.provenance.selected_hash,
            "master_hash": solution.provenance.master_hash,
            "certificates": certificates, "ok": ok,
        }));
        out.set("per_d", json!(per_d));
        out.write()?;
    }
    out.set("status", json!(status));
    out.write()?;
    Ok(SectorBoxReduceOutcome {
        report: Value::Object(out.fields.clone()),
        status,
    })
}
