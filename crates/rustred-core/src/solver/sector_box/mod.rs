//! Sector-box Laporta: one global row space over seeded sector boxes.
//!
//! The engine reduces the integrals of one family with a single row space and a
//! single column order:
//!
//! - rows are the family's ordinary IBP identities instantiated at seed
//!   integrals, plus the router's automorphism rows ([`CensusRouter`]);
//! - columns are integrals, ordered hardest first ([`ColumnOrder`]), with
//!   preferred masters forced to the easy end;
//! - seeds are chosen top-down by sector, sized from the demand;
//! - a modular image of the whole system (Zp, `p = 2^61 - 1` by default) is
//!   eliminated by one Symbolica `SparseRowReducer` with L patterns
//!   (the solver's `Discovery` with a [`ColumnOrder`]);
//! - the masters are the non-pivot columns carrying a nonzero reduced-row
//!   coefficient for some demanded integral, decided at two independent
//!   samples, and the rows needed to reproduce the result are selected from
//!   the L dependencies (Kira 3 style).
//!
//! For a fixed row space and column order every echelon form has the same
//! pivot set, so masters do not depend on row insertion order, batching or
//! worker count. Because every parameter is sampled, the modular structure
//! does not depend on `d` or on any other parameter value.
//!
//! Seeding, truncation and growth follow the published Kira algorithms
//! (arXiv:1705.05610, arXiv:2505.20197); the implementation is clean room
//! (papers and black-box behaviour only).
//!
//! This module is added in steps. This step contains:
//! - [`ColumnOrder`] presets and [`SlotPriority`] (the tie-break of the
//!   lexicographic part, Kira's propagator permutation scheme 1);
//! - [`SectorRouter`]: the [`IdentityRouter`] (every sector is its own
//!   representative; zero sectors from [`crate::sector::zero`]) and the
//!   [`CensusRouter`] (routes integrals onto representative sectors of the
//!   vacuum sector-symmetry census and supplies automorphism rows);
//! - the Zp row factory: IBP templates compiled once, instantiated at seeds
//!   and parameter samples, with routing of every term onto representative
//!   sectors and exact zero-sector decisions.
//! - the global modular system (one `Discovery` over every seeded row, rows
//!   inserted as batches easiest first, so the system is a function of the
//!   row set) and the selection kernel: the closure of a demand over U,
//!   restricted back-substitution to reduced rows and masters, row selection
//!   from the L dependencies, and the second-sample replay of the selected
//!   rows;
//! - seed boxes and regions (Kira's `(r, s, d)` boxes and their unions, with
//!   shell enumeration between an old and a new region).
//!
//! - the session [`BoxLaportaSession`]: top-down demand propagation through
//!   routes, Kira-box seeding ([`Seeding::KiraBox`], with Kira 3 numerator
//!   truncation), parallel row generation and batched insertion into the
//!   global modular system, the two-sample master selection with row
//!   selection, preferred masters (forced to the easy end of the column
//!   order) and per-sector reports with Lee-Pomeransky counts.
//!
//! - demand and staircase seeding ([`Seeding::Demand`], [`Seeding::Staircase`])
//!   with growth between rounds (Kira 3's tuning recipe, arXiv:2505.20197
//!   §3.1.2), the master check against preferred masters and expected
//!   per-class counts ([`MasterCheckMode`], Kira 3 `check_masters`), numerator
//!   tubes for rank-heavy demand ([`TubeOptions`]) and the +1 stability check
//!   ([`BoxOptions::stability`]).
//!
//! - the materialisation input: the selected rows re-instantiated over
//!   Q(params) from their provenance, compiled at a prime and probed along
//!   the modular pivots without a pivot search;
//!   [`BoxLaportaSession::probe_explicit`] gives the `(target, master)`
//!   values at an explicit point and prime (oracle comparisons).
//!
//! - the univariate finite-field lane ([`BoxLaportaSession::materialize_ff`]):
//!   every requested `(target, master)` coefficient reconstructed over Q in
//!   the one parameter left free, by [`crate::algebra::reconstruct`], and
//!   verified at a fresh prime.
//!
//! - the exact lane ([`BoxLaportaSession::materialize_exact`]), which replays
//!   the selected rows over Q(free parameters), and
//!   [`BoxLaportaSession::certify`], which checks a reduction against the
//!   span of the recorded rows, exactly or modulo a prime independent of the
//!   reconstruction;
//! - the solution exchange format `rustred-harness-solution.v1`: a writer
//!   ([`BoxSolution::to_harness_json`]) and a strict reader
//!   ([`BoxSolution::from_harness_json`]); see `docs/interfaces.md`.

mod driver;
mod exact;
mod facade;
mod ff;
mod harness;
mod modular;
mod order;
mod output;
mod probe;
mod router;
mod router_census;
mod router_orbit;
#[cfg(test)]
mod router_tests;
mod rows;
mod seeds;
mod select;
#[cfg(test)]
mod select_tests;
mod system;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

pub use driver::{
    BoxLaportaSession, CERTIFICATE_POINTS, DEFAULT_CERTIFICATE_PRIME, ExplicitSample,
    ExplicitTable, Lane, ParameterAssignment, PlanReport, RoundHook, census_targets,
    down_closure_representatives,
};
pub use exact::{BoxCertificate, CertificateMode};
pub use facade::{RouterChoice, solve_box_laporta};
pub use ff::{FaultInjection, FfOptions, FfReport};
pub use harness::{HARNESS_SOLUTION_SCHEMA, HarnessFamily, HarnessRecord};
pub use order::{ColumnOrder, SlotPriority};
pub(crate) use output::coefficient_of;
pub use output::{BoxProvenance, BoxRules, BoxSolution, ExactSolution};
pub use probe::LaneFailure;
pub use router::{IdentityRouter, Route, SectorRouter};
pub use router_census::CensusRouter;
pub use router_orbit::{MAX_ORBIT_GROUP_ORDER, ORBIT_ROUTER_VERSION, OrbitRouter};
pub use seeds::{SeedBox, SeedRegion, tube_seeds};

/// Default structure prime of the modular samples, `2^61 - 1`.
pub const DEFAULT_PRIME: u64 = (1 << 61) - 1;

/// The phase in which a modular sample proved unlucky.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoxPhase {
    /// A family condition vanishes at the sample point.
    Conditions,
    /// The second-sample replay of the selected rows changed a pivot.
    Replay,
    /// The second sample found a master outside the first sample's closure.
    MasterTest,
}

impl fmt::Display for BoxPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Conditions => "sample conditions",
            Self::Replay => "selected-row replay",
            Self::MasterTest => "two-sample master test",
        })
    }
}

/// Options of one sector-box session.
#[derive(Clone, Debug)]
pub struct BoxOptions {
    pub seeding: Seeding,
    pub order: ColumnOrder,
    pub sample: Sample,
    /// Opt-in caps; the default is no cap.
    pub limits: BoxLimits,
    /// Row-generation threads. Results do not depend on this number.
    pub workers: usize,
    /// Per-sector Lee-Pomeransky count (`MasterCounter`), reported per
    /// sector and compared with the in-box residuals.
    pub lp_gate: bool,
    /// Row insertion schedule of the modular elimination.
    pub insertion: Insertion,
    /// Kira 3 `truncate_sp` parameter `l` (arXiv:2505.20197 Eq. 9): a
    /// sector with `t` lines inherits numerator rank at most
    /// `max(1, t - l + 1, s_set)` from its supersectors, where `s_set` is
    /// the rank set explicitly for that sector by its own demand (0 when it
    /// has none). Explicit (demand) boxes are never capped; dots are never
    /// capped. `None` disables the truncation (Kira <= 2.3 inheritance).
    pub truncate: Option<i16>,
    /// Lexicographic tie-break priority of the slots in the column order.
    pub slot_priority: SlotPriority,
    /// Enlarge every seeded box by `(r, s, d)` once the masters have
    /// converged and require the same master set (Kira's `(11,2,4)` check).
    /// `None` (the default) skips the check.
    pub stability: Option<(u8, u8, u8)>,
    /// What the master check does with masters outside the preferred set
    /// or above the expected per-class count.
    pub master_check: MasterCheckMode,
    /// Expected master count per class, keyed by the Kira id of the
    /// representative sector (e.g. Lee-Pomeransky or Euler counts). Used
    /// by the master check and as the growth trigger for staircase seeding.
    pub expected_counts: Option<Arc<BTreeMap<u64, usize>>>,
    /// Numerator tubes for rank-heavy demand (staircase seeding only).
    pub tubes: Option<TubeOptions>,
    /// Staircase seeding with `expected_counts`: stop growing once every
    /// class with masters has exactly its expected count (no missing, no
    /// excess), instead of also growing classes whose masters lie on the
    /// box boundary. Too few seeds can only add (spurious) masters, so a
    /// class at its exact expected count is complete when the count is.
    /// Refused without staircase seeding or without `expected_counts`.
    pub settle_on_expected: bool,
    /// Rebuild the modular system at every seeding round after the first:
    /// all seeds so far are inserted again as ONE bottom-up batch into a
    /// fresh system, instead of inserting only the new seeds on top of the
    /// old U. Pivots and masters do not depend on it (same row space, same
    /// column order); the elimination cost does. An incremental batch on
    /// top of an old U is inserted after the old supersector rows, so new
    /// subsector rows forward-solve through their long spill pivot rows
    /// (the `TopDownLevels` effect); one rebuilt batch avoids it.
    /// Bottom-up insertion only (stability rounds stay incremental).
    pub rebuild_rounds: bool,
    /// Staircase growth raises every flagged level in the same round instead
    /// of the top flagged level only. Off by default: on a 4L one-mass
    /// quotient it flagged 26 sectors instead of 1 and planned 704 k instead
    /// of 63 k seeds for the next round, because with inheritance every grown
    /// level passes its box down to its whole subsector cone.
    pub grow_all_levels: bool,
    /// Staircase growth stays in the flagged sector's own box: subsectors
    /// inherit the un-grown box, and every flagged sector (all levels) grows
    /// each round. A lower sector grows only when it shows masters at its own
    /// dot limit in a later round (demand-driven cascade). Off by default: the
    /// default passes the grown box down to the whole subsector cone, which at
    /// five loops turned one level of growth into a near-global extra dot.
    pub growth_no_inherit: bool,
    /// Report, for every demanded integral, the support of its reduced row
    /// at the first modular sample (the masters it reduces to), in
    /// [`ModularReport::supports`]. Same-level links between non-nested
    /// sectors in these supports reveal relation clusters (cluster probes).
    pub report_supports: bool,
    /// Closure seeding without own boxes for covered demand: a demanded
    /// integral that already lies inside its sector's seeded region when it
    /// is first demanded (typically a derivative-closure target `m + e_s` of
    /// a master `m` that is not at its sector's limit) gets no own box, so
    /// nothing new is seeded in its sector and nothing new is passed down to
    /// its subsectors. Off by default.
    ///
    /// It CHANGES THE MASTER SET: the row space is smaller, so some reducible
    /// integrals can stay as (fake) masters and a same-level relation cluster
    /// can get another representative. The differential system is the same,
    /// written on a non-minimal basis. Measured at four loops (one-mass
    /// propagator family, derivative closure with staircase growth): 350
    /// instead of 347 masters with 73 % fewer seeds; the DE is exactly
    /// equivalent to the 225-master reference DE (every extra master is an
    /// exact combination with the right derivatives). At five loops the
    /// closure of the interior masters then adds no seeds instead of
    /// multiplying them by 2.8.
    pub closure_no_own_box: bool,
    /// With `growth_no_inherit` and `rebuild_rounds`: a hard budget on the
    /// seeds of the rebuilt batch. Each growth round grows the highest
    /// flagged levels only, as many levels as keep all seeds within the
    /// budget (counted by a dry run of the next round's plan); the lower
    /// flags are recomputed after that round. A round whose top flagged level
    /// alone exceeds the budget stops the session with a
    /// [`LimitKind::Rows`] error. Off by default (`None`). Measured at four
    /// loops: a grown level clears its own boundary masters and pushes the
    /// boundary one level down, so the budget sequences the growth but does
    /// not make the final batch smaller than growing all levels at once.
    pub growth_budget_seeds: Option<usize>,
    /// Forward step of the modular elimination ([`Elimination`]).
    pub elimination: Elimination,
    /// solve-elim: with a routing router, keep every routed integral `J` as
    /// a column of its own with ONE row `J - route(J)` per system, instead
    /// of expanding its route in every row that touches it (Kira's symmetry
    /// equations). Routed sectors are ordered harder than representative
    /// sectors with the same number of lines, so the pivots and masters on
    /// representative columns are those of the routed system. Off by default.
    pub route_rows: bool,
    /// solve-t266: growth of Kira-box seeding ([`Seeding::KiraBox`]): at most
    /// this many growth steps per sector (0, the default: the boxes are final,
    /// as before). A sector grows when it holds more masters than its
    /// expected count ([`Self::expected_counts`], else its Lee-Pomeransky
    /// count): one more dot (and `r`) when one of its masters lies on the dot
    /// limit of its box or carries no numerator, one more numerator when one
    /// lies on the numerator limit. Rounds repeat (with
    /// [`Self::rebuild_rounds`]: one fresh bottom-up batch each) until no
    /// sector is above its count or every such sector has used its steps.
    pub kira_growth: u8,
    /// solve-t266: with [`Self::kira_growth`], a grown sector's dots pass
    /// down to its subsectors (every subsector gets at least the dot growth
    /// of its grown supersectors); off: the growth stays in the grown
    /// sector's own box and a subsector grows only when it is itself above
    /// its count in a later round.
    pub kira_growth_inherit: bool,
    /// solve-t266: demand seeding ([`Seeding::Demand`]) grows only the
    /// sectors above their expected (or Lee-Pomeransky) count, not every
    /// sector with a master on its box boundary (a sector whose masters are
    /// all genuine, e.g. the dotted corners of the top, would otherwise grow
    /// and pass its larger box down to its whole subsector cone).
    pub growth_excess_only: bool,
    /// solve-t266: explicit seeds need not be closed under the stabiliser of
    /// their sector (the automorphism-closure check skips their rows): for
    /// seed lists ranked towards a target. Off by default.
    pub explicit_seeds_asymmetric: bool,
    /// solve-t266: the selection's second-sample master test by the bunch
    /// kernel along the modular pivots (rows at the second sample, every
    /// first-sample candidate live) instead of a second elimination with
    /// pivot search (Symbolica's reducer). Same verdicts; less time and
    /// memory. Off by default.
    pub second_sample_kernel: bool,
}

/// Row insertion schedule. Pivots and masters do not depend on it (one row
/// space, one column order); the elimination cost does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Insertion {
    /// Plan every level's boxes top-down, then insert all new rows as one
    /// batch, easiest leading integral first (lowest sectors first), so
    /// subsector columns already have pivots when supersector rows arrive.
    #[default]
    BottomUp,
    /// Insert each sector level as it is planned, highest level first, and
    /// size subsector boxes from the U-closure of the demand. Supersector
    /// rows that are dependent on their own sector then become long pivot
    /// rows in subsectors ("spill"), which makes elimination slower.
    TopDownLevels,
}

/// The forward step of the modular elimination (solve-elim). Pivots, masters
/// and every value do not depend on it (one row space, one column order); U,
/// the L patterns, the selected rows and the cost do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Elimination {
    /// GPLU: subtract pivot rows while the leading column has a pivot, keep
    /// the tail as it is (numerica `add_row`).
    #[default]
    Lead,
    /// Full reduction against the pivots present: every column of the row
    /// that has a pivot is substituted (numerica `add_row_with_back_subs`).
    /// With rows inserted easiest leading integral first this is the
    /// bottom-up Laporta / Kira pass (Kira's pyRed `solve` with insertall):
    /// U rows carry non-pivot columns only (at their insertion), so no later
    /// row re-walks a chain of unreduced tails. Serial.
    Full,
}

impl Default for BoxOptions {
    fn default() -> Self {
        Self {
            // One dot and one numerator in every sector, any number of lines.
            seeding: Seeding::KiraBox { r: 63, s: 1, d: 1 },
            order: ColumnOrder::Numeric,
            sample: Sample::default(),
            limits: BoxLimits::default(),
            workers: 1,
            lp_gate: true,
            insertion: Insertion::BottomUp,
            truncate: None,
            slot_priority: SlotPriority::Natural,
            stability: None,
            master_check: MasterCheckMode::Report,
            expected_counts: None,
            tubes: None,
            settle_on_expected: false,
            rebuild_rounds: false,
            report_supports: false,
            grow_all_levels: false,
            growth_no_inherit: false,
            closure_no_own_box: false,
            growth_budget_seeds: None,
            elimination: Elimination::Lead,
            route_rows: false,
            kira_growth: 0,
            kira_growth_inherit: false,
            growth_excess_only: false,
            explicit_seeds_asymmetric: false,
            second_sample_kernel: false,
        }
    }
}

/// Seed placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seeding {
    /// Kira's box: in every nonzero subsector of a demanded sector, all
    /// integrals with `r <= r`, `s <= s` and at most `d` dots (non-demand
    /// subsectors with `s` capped by [`BoxOptions::truncate`]).
    KiraBox { r: u8, s: u8, d: u8 },
    /// Top-down demand: a sector holding demanded integrals gets the
    /// `(r, s, dots)` hull of that demand plus `(extra_r, extra_s, extra_r)`;
    /// every nonzero subsector inherits the `(s, dots)` hull of its
    /// supersectors' boxes (rows of a parent box reach a subsector with the
    /// same dots), and with [`Insertion::TopDownLevels`] also the hull of
    /// the integrals the U-closure still needs there. There is no absolute
    /// dot cap: a sector grows by one dot (and in `s` when needed) when a
    /// master lies on its box boundary or exceeds its Lee-Pomeransky count,
    /// at most `max_growth` times.
    Demand {
        extra_r: u8,
        extra_s: u8,
        max_growth: u8,
    },
    /// Staircase: a sector holding demanded integrals gets the union (not
    /// the hull) of the boxes `(s <= R_i + s_pad, dots <= dots_i + d_pad)`
    /// over its demanded integrals `i`; every nonzero subsector inherits
    /// the union of its supersectors' boxes (dot caps unchanged, numerator
    /// rank capped by [`BoxOptions::truncate`]). Representatives reached
    /// only through routed subsectors inherit like direct subsectors.
    ///
    /// Growth follows Kira 3's tuning recipe (arXiv:2505.20197 §3.1.2),
    /// one line level at a time from the top: a class with more masters
    /// than expected (expected counts, else its Lee-Pomeransky count when
    /// the LP gate is on, else extra masters under
    /// [`MasterCheckMode::Grow`]) raises its `s` by one, or `l` is lowered
    /// (so that the level's cap rises by one) when at least half of the
    /// classes of that level need it; a
    /// master with numerators or on the dot boundary raises its class's
    /// dots by one. Each class grows at most `max_growth` times.
    Staircase {
        s_pad: u8,
        d_pad: u8,
        max_growth: u8,
    },
}

/// Numerator tubes for rank-heavy demand (staircase seeding only; ENGINE-
/// PLAN M7, Kira addendum §3.2 step 4).
///
/// A demanded integral `n` of rank `R >= min_rank` in a sector with `t`
/// lines no longer asks for the full box `s <= R` of its sector. Instead:
/// - its sector is seeded with the tube of integrals whose numerator
///   monomial is `u * y`, with `u` dividing the numerator `N(n)` of `n` and
///   `y` any monomial of degree at most `halo` in the sector's ISPs, and
///   with at most `dots(n) + d_pad` dots (any distribution over the lines);
/// - its sector's own box is `(min_rank - 1 + s_pad, dots(n) + d_pad)`;
/// - subsectors inherit the box `(R + s_pad, dots(n) + d_pad)` as if it
///   were seeded, capped by Kira 3 Eq. 9 like every inherited box.
///
/// Tube seeds carry no automorphism rows: their symmetry images leave the
/// tube. Class growth (`s`) widens the halo, dot growth the dots; the
/// stability check adds `delta.s` to the halo and `delta.d` to the dots.
///
/// With `subsector_halo`, the subsectors of a tube target's sector get
/// sub-tubes as well: every member sector `M` below the target's sector is
/// seeded (through its route onto the class representative) with the
/// target's tube over `M`'s own ISPs, the pinched lines included, with
/// halo `subsector_halo`. These are the integrals the tube's rows produce
/// in subsectors, so a large `l` can keep the inherited boxes small.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TubeOptions {
    /// At least 1 (refused otherwise).
    pub min_rank: u8,
    pub halo: u8,
    pub subsector_halo: Option<u8>,
}

/// What the master check (Kira 3 `check_masters`, arXiv:2505.20197 §3.6)
/// does besides reporting.
///
/// The check needs a reference: with neither [`BoxOptions::expected_counts`]
/// nor a preferred set it has nothing to compare against, and it passes
/// trivially in every mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MasterCheckMode {
    /// Report only.
    #[default]
    Report,
    /// Masters outside a nonempty preferred set (the preferred list is
    /// taken as complete) and classes above their expected count trigger
    /// growth of their class (staircase and demand seeding).
    Grow,
    /// As `Grow`, and `extend` fails with [`crate::solver::SolverError::MasterCheck`]
    /// when extra masters, missing or excess classes remain after growth, or
    /// when the +1 stability check ([`BoxOptions::stability`]) finds another
    /// master set. A refusal fails the session: every later `extend` is
    /// refused with the same verdict, and the session keeps no selection,
    /// so it can neither materialise nor be checkpointed. In `Report` and
    /// `Grow` an unstable system is only reported
    /// (`ModularReport::stable == Some(false)`): its masters are those of
    /// the enlarged system, and they are not checked for stability
    /// themselves.
    Strict,
}

/// Outcome of the master check, against the preferred set (after routing
/// onto representatives) and the expected per-class counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MasterCheckReport<const N: usize> {
    /// Masters that are not preferred (only when the preferred set is
    /// nonempty).
    pub extra: Vec<[i16; N]>,
    /// Preferred integrals that are not masters: reducible to other
    /// masters, or zero. This is [`ModularReport::preferred_not_masters`]
    /// followed by the preferred integrals of proved-zero sectors (which
    /// `ModularReport` counts in `zero_demand`).
    pub unneeded: Vec<[i16; N]>,
    /// `(class, expected, found)` with fewer masters than expected. More
    /// seeds only add masters, so this is not under-seeding: it points to a
    /// wrong expected count or a symmetry that the router does not know.
    /// Growth does not act on it; `Strict` refuses it.
    pub missing: Vec<(u32, usize, usize)>,
    /// `(class, expected, found)` with more masters than expected.
    pub excess: Vec<(u32, usize, usize)>,
    /// `(class, masters, expected)` for every class with masters or an
    /// expected count.
    pub per_class: Vec<(u32, usize, Option<usize>)>,
}

impl<const N: usize> MasterCheckReport<N> {
    /// No extra masters and every class with an expected count matches.
    pub fn passed(&self) -> bool {
        self.extra.is_empty() && self.missing.is_empty() && self.excess.is_empty()
    }
}

/// The modular sample. Parameters (including `d`) are drawn from `seed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub prime: u64,
    pub seed: u64,
}

impl Default for Sample {
    fn default() -> Self {
        Self {
            prime: DEFAULT_PRIME,
            seed: 0x5345_4354_4f52_424f,
        }
    }
}

/// Opt-in caps. Exceeding one is a typed [`crate::solver::SolverError::Limit`]
/// error. The default is no cap: memory is the caller's admission policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoxLimits {
    pub max_rows: usize,
    pub max_columns: usize,
    pub max_u_nnz: usize,
    pub max_l_entries: usize,
    pub max_selected: usize,
    /// Cap on the structural estimate of the modular state (U, L, columns,
    /// provenance), not on allocator bytes.
    pub max_bytes: usize,
    pub wall: Option<Duration>,
}

impl Default for BoxLimits {
    fn default() -> Self {
        Self {
            max_rows: usize::MAX,
            max_columns: usize::MAX,
            max_u_nnz: usize::MAX,
            max_l_entries: usize::MAX,
            max_selected: usize::MAX,
            max_bytes: usize::MAX,
            wall: None,
        }
    }
}

/// Which cap a [`crate::solver::SolverError::Limit`] refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitKind {
    Rows,
    Columns,
    UNonzeros,
    LEntries,
    Selected,
    Bytes,
    Wall,
}

impl fmt::Display for LimitKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Rows => "rows",
            Self::Columns => "columns",
            Self::UNonzeros => "U nonzeros",
            Self::LEntries => "L entries",
            Self::Selected => "selected rows",
            Self::Bytes => "structural bytes",
            Self::Wall => "wall seconds",
        })
    }
}

/// Work of one insertion batch or selection step.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PhaseStats {
    pub phase: String,
    pub seeds: usize,
    pub rows: usize,
    /// Terms of the generated rows.
    pub terms: usize,
    /// Router automorphism rows among `rows`.
    pub automorphism_rows: usize,
    pub columns: usize,
    pub rank: usize,
    pub u_nnz: usize,
    pub l_entries: usize,
    pub selected: usize,
    /// Wall seconds of row generation in this phase.
    pub generation_seconds: f64,
    /// Wall seconds of modular elimination (or selection) in this phase.
    pub seconds: f64,
    /// Structural estimate of resident modular state, not allocator bytes.
    pub bytes: usize,
}

/// Session totals plus one entry per phase.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BoxStats {
    pub seeds: usize,
    pub rows: usize,
    /// Terms of the rows of the current system.
    pub terms: usize,
    pub automorphism_rows: usize,
    pub empty_rows: usize,
    pub columns: usize,
    pub rank: usize,
    pub u_nnz: usize,
    pub l_entries: usize,
    pub column_batches: usize,
    pub generation_seconds: f64,
    pub elimination_seconds: f64,
    pub selection_seconds: f64,
    pub lp_seconds: f64,
    pub phases: Vec<PhaseStats>,
}

/// Per-sector outcome of one `extend`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectorReport {
    /// Kira sector id `sum 2^i` over active slots.
    pub id: u32,
    pub lines: usize,
    /// The hull of the seeded region, if any.
    pub seed_box: Option<SeedBox>,
    /// The seeded region (maximal boxes); one box unless staircase seeded.
    pub seed_region: Vec<SeedBox>,
    /// Seeds of the region (tube seeds included) and of its hull (rows
    /// versus the hull; the hull covers the full boxes of tube targets).
    pub seeds: usize,
    pub hull_seeds: usize,
    /// Tube seeds outside the region.
    pub tube_seeds: usize,
    pub masters: usize,
    /// `Some(k)` for a Lee-Pomeransky count, `None` for no verdict or no gate.
    pub lp: Option<usize>,
    pub lp_no_verdict: bool,
    /// Non-pivot columns of this sector inside its seeded box.
    pub in_box_residuals: usize,
    /// Growth steps applied to this sector.
    pub growth: u8,
    /// Expected master count of this class, when given.
    pub expected: Option<usize>,
}

/// Result of the modular phase of `extend`.
#[derive(Clone, Debug, PartialEq)]
pub struct ModularReport<const N: usize> {
    /// Masters in column order (hardest first).
    pub masters: Vec<[i16; N]>,
    pub sectors: Vec<SectorReport>,
    /// Demanded integrals (targets and preferred) after zero-sector removal.
    pub demand: usize,
    /// Targets and preferred integrals in proved-zero sectors.
    pub zero_demand: usize,
    /// Preferred integrals (after routing onto their representative sector)
    /// that are NOT masters: reducible to easier preferred integrals or to
    /// other masters. Preferred integrals of zero sectors are not listed here
    /// (they count in `zero_demand`).
    pub preferred_not_masters: Vec<[i16; N]>,
    pub closure_columns: usize,
    pub closure_pivots: usize,
    pub candidates: usize,
    /// Selected original rows (L-dependency closure of the closure pivots).
    pub selected_rows: usize,
    /// blake3 of the sorted pivot integrals of the whole system.
    pub pivot_hash: String,
    /// blake3 of the selected rows' provenance `(seed, source)`, in order.
    pub selected_hash: String,
    /// blake3 of the masters.
    pub master_hash: String,
    /// Masters nonzero at the first sample / at the replay sample.
    pub masters_first_sample: usize,
    pub masters_second_sample: usize,
    pub rounds: usize,
    /// Sectors grown in each round, by id (empty with Kira boxes).
    pub growth: Vec<Vec<u32>>,
    /// `Some(true)` when the enlarged system reproduced the master set;
    /// `None` without a stability check. A call that seeded nothing reports
    /// the verdict of the last check.
    pub stable: Option<bool>,
    /// Masters before the stability enlargement (equal to `masters` when
    /// stable).
    pub masters_before_stability: Vec<[i16; N]>,
    /// Sectors whose in-box residuals fell below their LP count at some step
    /// (identity routing only: symmetry rows legitimately go below LP).
    pub monitor_violations: Vec<(u32, usize, usize)>,
    /// Kira 3 `check_masters` analogue.
    pub master_check: MasterCheckReport<N>,
    /// The truncation parameter `l` in force at the end (growth may lower
    /// it); `None` without truncation.
    pub truncate: Option<i16>,
    /// With [`BoxOptions::report_supports`]: each demanded integral (after
    /// routing) with the masters of its reduced row at the first modular
    /// sample (a zero coefficient at that sample is possible but unlikely);
    /// empty otherwise.
    pub supports: Vec<([i16; N], Vec<[i16; N]>)>,
    /// Seeds of the whole session, and the seeds the hull of every seeded
    /// region would need (rows versus the hull).
    pub seeds: usize,
    pub hull_seeds: usize,
    pub seconds: f64,
}
