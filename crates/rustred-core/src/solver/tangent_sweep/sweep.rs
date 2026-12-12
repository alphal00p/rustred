//! The sweep over the sectors of a top sector: one value of the dimension and
//! one prime.
//!
//! The demand (a weighted sum of integrals of one family, several right-hand
//! sides at once) is processed from the sector with the most lines down. The
//! integrals of a sector are reduced by its local solve ([`LearnedSector`]):
//! the local masters become *terminals* of the sweep, the pinched terms are
//! added to the demand of the sectors below. Scaleless sectors are dropped.
//! A sector whose structure is already known is replayed, otherwise learned.
//!
//! The reductions of a sector are, by option, checked by the integrand
//! identity ([`certify`]).
//!
//! The sweep is exact: it only subtracts multiples of relations. Its terminals
//! are not independent; the relations among them (`null` right-hand sides, which
//! are identities of the family and must reduce to zero on independent
//! terminals) eliminate them in [`SweepResult::eliminate`].

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rand::{Rng, SeedableRng};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::family::IntegralFamily;

use super::super::SolverError;
use super::boxes::{BoxRules, MAX_DOTTED, MAX_POWER, SectorBox};
use super::cache::{
    PrefetchUse, SectorTables, SweepCache, SweepCacheOptions, TableKey, write_atomic,
};
use super::certificate::{CertificateContext, CertificateOptions};
use super::fields::TangentFields;
use super::flat::{Bundle, Layout, SweepShape, add_to_bundle, unite};
use super::local::{FlatReduction, LearnOptions, LearnedSector, SectorReduction, WeightedIntegral};
use super::point::{Fe, SweepPoint};
use super::prefetch::Prefetch;
use super::structure::{
    BoxChoice, SECTION_COST, SECTION_PROVENANCE, SectionTag, SectorStructure, is_refusal,
};
use super::threads::with_threads;

/// Version of the sweep's files (checkpoints, structure names). 5 since the sector
/// reports of a checkpoint are JSON (a report leaves out the series it does not have).
pub const SWEEP_VERSION: u32 = 5;

/// Largest degree of the numerator of a free column that counts as a local
/// master; a free column of a higher degree within the demanded degrees means
/// that the box is too small.
pub(super) const MAX_MASTER_RANK: usize = 2;

/// Degrees of the fields, tried in this order.
pub(super) const FIELD_DEGREES: std::ops::RangeInclusive<usize> = 2..=3;

/// Enlargements of a box that stays open.
const MAX_EXTRA_MARGIN: usize = 3;

/// Options of [`sweep`].
#[derive(Clone)]
pub struct SweepOptions {
    /// Lines of the top sector.
    pub top: Vec<usize>,
    /// Fewest lines that are swept (a pushed integral of a sector with fewer
    /// lines is an error unless it is scaleless).
    pub min_lines: usize,
    pub rules: BoxRules,
    /// Lines that are dotted in the boxes of all sectors that have them, with the
    /// largest powers. Relations with a dot can reduce integrals without dots that
    /// those of an undotted box of any degree leave.
    pub box_dots: Vec<(usize, usize)>,
    /// Cut lines: integrals without one of them are dropped. A sweep with a
    /// cut has no certificate (the integrand identity needs every term).
    pub cut: Vec<usize>,
    /// Threads: sectors of one level in parallel; 0 uses the caller's pool, 1
    /// runs on the calling thread.
    pub workers: usize,
    /// Zero sectors, fields and structures shared with other sweeps of the
    /// family; `None` keeps none.
    pub cache: Option<Arc<SweepCache>>,
    /// Structures are kept under names with this prefix: sweeps of very
    /// different degrees have their own.
    pub class: String,
    /// A class whose structures are taken where they are large enough; those that
    /// are not are kept in the sweep's own class, and these stay as they are.
    pub base_class: Option<String>,
    /// Whether a sector without a known structure is learned; otherwise it is
    /// an error.
    pub learn: bool,
    /// The state after every level is written here and the sweep resumes from
    /// the last complete one.
    pub checkpoints: Option<PathBuf>,
    /// Certificate of every reduction; `None` switches it off.
    pub certificate: Option<CertificateOptions>,
    /// Random relations that a replay tests.
    pub replay_relations: usize,
    /// Random numbers of the learns and of the injected rows.
    pub seed: u64,
    /// Further right-hand sides that are zero ([`NullRows`]).
    pub nulls: NullRows,
    /// Test hook: a fault that the telescoped check must see.
    #[doc(hidden)]
    pub fault: Option<SweepFault>,
    /// A series sweep ([`SeriesOptions`]); `None` (the default) is the sweep of
    /// values.
    pub series: Option<SeriesOptions>,
    /// With `workers > 1`: the fields of the sectors below the top level are made
    /// ahead by workers that would wait at a level barrier (`super::prefetch`); the
    /// result is the same. On by default ([`PREFETCH_VARIABLE`] `=0` switches the
    /// default off, for measurements).
    pub prefetch_fields: bool,
    /// A series sweep of a single point in one chunk that may extend an earlier one
    /// of fewer orders at the same point ([`SeriesResume`]); `None` (the default)
    /// starts at order 0.
    pub resume: Option<Arc<SeriesResume>>,
}

/// T6 v2: what series sweeps keep to be extended to more orders at the same point
/// ([`SweepOptions::resume`]). Per sweep (its options, point and the order 0 of its
/// demands) it keeps the terminals so far and what its sectors carry into the next
/// order (their boxes, structures and the multipliers of the last order, as between
/// the chunks of [`SeriesOptions::chunk_orders`]); a sweep of `N` orders after one
/// of `M < N` with the same first `M` orders of the demands sweeps only the orders
/// `M..N`. The terminals are those of a sweep of `N` orders from the start; the
/// sectors and costs of the result are those of the orders swept. A sweep that
/// cannot be extended (another demand, `M < 2` with null rows, a sector whose new
/// orders need a larger box) starts at order 0.
///
/// One handle serves the sweeps of one prime and point; drop it (or
/// [`SeriesResume::clear`]) when the point is done: what the sectors carry is held
/// in memory until then.
#[derive(Default)]
pub struct SeriesResume {
    sweeps: Mutex<HashMap<u64, Resumed>>,
    extended: AtomicUsize,
    started: AtomicUsize,
}

/// One sweep kept by a [`SeriesResume`].
struct Resumed {
    orders: usize,
    /// The digest of the demands' orders below `orders`.
    prefix: u64,
    terminals: Vec<Terminals>,
    carry: HashMap<(usize, u64), Carry>,
}

impl SeriesResume {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sweeps that extended an earlier one.
    pub fn extended(&self) -> usize {
        self.extended.load(Ordering::Relaxed)
    }

    /// Sweeps that started at order 0.
    pub fn started(&self) -> usize {
        self.started.load(Ordering::Relaxed)
    }

    /// Forget every sweep (and what its sectors carry).
    pub fn clear(&self) {
        self.sweeps.lock().expect("resume").clear();
    }
}

/// The variable that switches the default of [`SweepOptions::prefetch_fields`] off
/// with `0`.
pub const PREFETCH_VARIABLE: &str = "RUSTRED_SWEEP_PREFETCH";

/// A sweep of truncated series in `t = d - d0` (T6): the point of the sweep is
/// `d0`, and right-hand side `m * orders + k` is the coefficient of `t^k` of
/// demand `m`. Every sector is solved ONCE at `d0` (learned or replayed as in a
/// sweep of values); each order costs one correction `u_k = w_k - A1^T
/// lambda_{k-1}` (`A1` the dimension parts of the rows, which are of degree one
/// in `d`), one application of the elimination and one push. Terminal `k` of
/// demand `m` is the coefficient of `t^k` of that demand's terminal, exactly:
/// nothing is reconstructed in the sweep, and the coefficients as rational
/// functions of `d` follow from the series by a Pade approximant
/// ([`crate::algebra::reconstruct::series::pade`]).
///
/// A series sweep has no certificate (it is of a point, not of a series); its null
/// rows have orders 0 and 1 only. Its boxes are chosen as in a sweep of values at
/// `d0` (on order zero of the demand, the demand at `d0`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeriesOptions {
    /// Orders per demand (`N >= 1`).
    pub orders: usize,
    /// Orders pushed together, in one pass over the used relations with
    /// `B`-wide multiply-adds (`B >= 1`, at most the orders of a chunk). It
    /// changes no value.
    pub push_block_width: usize,
    /// Orders per chunk of the lattice (`K >= 1`): the whole lattice is swept for
    /// `K` orders at a time, so the pending demand holds `K` orders and the
    /// memory does not grow with `N`. Between chunks each sector keeps its box,
    /// its structure and the multipliers of the last order of the chunk (which
    /// make the correction and the `P1` push of the next order); the fields, the
    /// rows and the push tables are those of the sweep's cache (with
    /// [`super::SweepCacheOptions::keep_fields`] in memory), and every chunk
    /// replays the sector at `d0` again. The terminals are the same as in one
    /// chunk. `None`, or `K >= N`: one chunk. With null rows `K >= 2`: their orders
    /// 0 and 1 are in the first chunk.
    pub chunk_orders: Option<usize>,
}

impl SeriesOptions {
    /// The default of [`Self::push_block_width`].
    pub const DEFAULT_PUSH_BLOCK_WIDTH: usize = 64;

    /// `orders` orders, pushed [`Self::DEFAULT_PUSH_BLOCK_WIDTH`] at a time, in one
    /// chunk.
    pub fn new(orders: usize) -> Self {
        Self {
            orders,
            push_block_width: Self::DEFAULT_PUSH_BLOCK_WIDTH,
            chunk_orders: None,
        }
    }

    /// Orders per chunk, `None` for one chunk.
    fn chunk(&self) -> Option<usize> {
        self.chunk_orders.filter(|&chunk| chunk < self.orders)
    }
}

/// Further right-hand sides that are zero: at every sector they get random
/// relations of it, with all their terms. The terminals of such a right-hand
/// side are a relation among the terminals ([`SweepResult::eliminate`]).
///
/// The rows are of low degree, whatever the degree of the demands: the
/// relations among the terminals are few, and one of a low degree costs little.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NullRows {
    /// Right-hand sides.
    pub count: usize,
    /// Random relations per right-hand side and sector. (The same ones at every
    /// point: a relation that few of them give must not be found at one point and
    /// missed at another.)
    pub rows: usize,
    /// Largest numerator degree of the seeds. (Not `everywhere`, seeds of all
    /// degrees up to those of the demand: [`NullRows::of_demands`].)
    pub seed_degree: usize,
    /// Rows in every sector of the lattice, also without a demand: the box of
    /// a sector then holds the rows as well as the demand. Otherwise only in
    /// sectors with a demand, and only rows that its degree and its powers
    /// hold.
    pub everywhere: bool,
    /// With `everywhere`: the largest powers of the seeds' lines.
    pub dots: Vec<(usize, usize)>,
}

impl NullRows {
    /// Random relations of all degrees that the demand of a sector holds. The
    /// multipliers of a reduction are fixed only up to relations between the
    /// relations of a box; what such a relation leaves in the sectors below is a
    /// relation among the terminals. Coefficients are unique only when the
    /// terminals obey none of those. Rows of a low degree ([`Self::everywhere`])
    /// do not reach all of them.
    pub fn of_demands(count: usize) -> Self {
        Self {
            count,
            seed_degree: MAX_POWER,
            ..Self::default()
        }
    }
}

impl Default for NullRows {
    fn default() -> Self {
        Self {
            count: 0,
            rows: 32,
            seed_degree: 1,
            everywhere: false,
            dots: Vec::new(),
        }
    }
}

/// A fault that a test puts into a sweep; the telescoped check (pushes) or the
/// certificate (null rows) must see it.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SweepFault {
    /// One pushed integral is lost.
    LostPush,
    /// One pushed integral is added twice.
    DoubledPush,
    /// One pushed coefficient is wrong by one.
    ChangedPush,
    /// One coefficient of the first null right-hand side of every sector is wrong
    /// by one.
    ChangedNullRow,
}

impl Default for SweepOptions {
    fn default() -> Self {
        Self {
            top: Vec::new(),
            min_lines: 1,
            rules: BoxRules::measured(),
            box_dots: Vec::new(),
            cut: Vec::new(),
            workers: 1,
            cache: None,
            class: String::new(),
            base_class: None,
            learn: true,
            checkpoints: None,
            certificate: Some(CertificateOptions::default()),
            replay_relations: 4_000,
            seed: 7,
            nulls: NullRows::default(),
            fault: None,
            series: None,
            prefetch_fields: std::env::var(PREFETCH_VARIABLE)
                .map_or(true, |value| value.trim() != "0"),
            resume: None,
        }
    }
}

/// What happened in one sector.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SectorReport {
    /// Lines of the sector (top slots).
    pub lines: Vec<usize>,
    /// Whether the structure was replayed (else learned).
    pub replayed: bool,
    pub rank: usize,
    pub states: usize,
    pub columns: usize,
    pub fields: usize,
    /// Local masters with a nonzero coefficient, in any right-hand side.
    pub masters: usize,
    pub pushed: usize,
    /// Certified reductions (0 when the certificate is off).
    pub certified: usize,
    /// Enlargements of the box beyond the rules.
    pub enlarged: usize,
    /// Whether the replayed box is one whose learn started from a larger rank than
    /// this demand needs (only in a sweep that does not learn: one that learns
    /// learns the smaller box).
    #[serde(default)]
    pub larger: bool,
    /// Whether a right-hand side has a local master of a degree that counts as
    /// too high, after all enlargements and with the fields of every degree.
    pub open: bool,
    /// Degree of the fields.
    pub field_degree: usize,
    /// Largest elimination front.
    pub front: usize,
    /// Pinched terms added up in the pushes.
    pub pinched_terms: usize,
    pub field_seconds: f64,
    /// Rows and push targets (not made again when they are kept).
    pub table_seconds: f64,
    /// Learn or replay: blocks, fronts, and the rest of it.
    pub solve_seconds: f64,
    pub block_seconds: f64,
    pub front_seconds: f64,
    pub check_seconds: f64,
    /// The reductions: adjoints, pushes, and (in `reduce_seconds`) the rest.
    pub reduce_seconds: f64,
    pub adjoint_seconds: f64,
    pub push_seconds: f64,
    pub certificate_seconds: f64,
    /// The series reduction of a series sweep ([`SweepOptions::series`]); `None`
    /// in a sweep of values, whose report leaves it out (the reports of values are as
    /// before the series sweeps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<SeriesReport>,
}

/// What the series reduction of one sector did (all demands, the orders of one
/// chunk). A sweep in chunks of orders has one report per sector and chunk.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SeriesReport {
    /// The first order of the chunk and the orders in it.
    pub first_order: usize,
    pub orders: usize,
    /// Orders pushed together.
    pub push_block_width: usize,
    /// Relations of the elimination (slots of the multipliers).
    pub slots: usize,
    /// Seconds of the corrections `A1^T lambda`, of the applications of the
    /// elimination, and of the pushes.
    pub correction_seconds: f64,
    pub adjoint_seconds: f64,
    pub push_seconds: f64,
    /// Multiply-adds of the corrections.
    pub correction_terms: u64,
    /// Events of the elimination applied.
    pub adjoint_events: u64,
    /// In-sector terms subtracted by the applications.
    pub adjoint_terms: u64,
    /// Nonzero multipliers.
    pub used: u64,
    /// Pinching terms visited by the pushes.
    pub push_terms: u64,
}

/// Terminals of one right-hand side: `(integral, coefficient)`.
pub type Terminals = BTreeMap<Vec<i16>, u64>;

/// The terminals of all right-hand sides.
#[derive(Clone, Debug)]
pub struct SweepResult {
    /// Per right-hand side: the terminals.
    pub terminals: Vec<Terminals>,
    pub sectors: Vec<SectorReport>,
    /// Wall seconds.
    pub seconds: f64,
    /// Sum over the sectors of their wall seconds (their processor seconds, up
    /// to waiting and the parallel parts within a sector).
    pub processor_seconds: f64,
    /// Integrals dropped in scaleless sectors.
    pub dropped: usize,
    /// Whether the telescoped check was made: the demands minus the terminals
    /// minus the dropped integrals equal the sum of the divergences of all
    /// sectors, at the random points of the certificate. It sees a lost, doubled or
    /// wrongly routed push, which no sector's own certificate sees. `false`
    /// when the certificate is off.
    pub telescoped: bool,
}

/// The result of [`SweepResult::eliminate`].
#[derive(Clone, Debug)]
pub struct Elimination {
    /// The right-hand sides on the independent terminals.
    pub terminals: Vec<Terminals>,
    /// Independent terminals.
    pub independent: Vec<Vec<i16>>,
    /// Number of relations found.
    pub relations: usize,
}

impl SweepResult {
    /// Add the sectors and the cost of another sweep, not its terminals.
    pub(super) fn join_report(&mut self, other: SweepResult) {
        self.sectors.extend(other.sectors);
        self.seconds += other.seconds;
        self.processor_seconds += other.processor_seconds;
        self.dropped += other.dropped;
        self.telescoped &= other.telescoped;
    }

    /// Add the sweep of a chunk of a series sweep, of the `count` orders from
    /// `first` on of series of `orders` orders: its terminals to those of the
    /// orders, its sectors and costs to these.
    fn join_chunk(&mut self, part: SweepResult, first: usize, count: usize, orders: usize) {
        for (index, terminals) in part.terminals.into_iter().enumerate() {
            let (series, order) = (index / count, index % count);
            self.terminals[series * orders + first + order] = terminals;
        }
        self.sectors.extend(part.sectors);
        self.seconds += part.seconds;
        self.processor_seconds += part.processor_seconds;
        self.dropped += part.dropped;
    }

    /// Eliminate the dependent terminals of the first `count` right-hand sides
    /// with the relations that the later ones (`null`s, sums that are zero for
    /// all terminals) give: the hardest terminals are eliminated first, so the
    /// independent ones are the easiest of a family of dependent integrals.
    ///
    /// The prime must be the prime of the sweep. The right-hand sides from
    /// number `count` on must be zero: one that is not is taken for a relation
    /// all the same. `count` beyond their number is an error.
    pub fn eliminate(&self, prime: u64, count: usize) -> Result<Elimination, SolverError> {
        if count > self.terminals.len() {
            return Err(SolverError::InvalidInput(format!(
                "{count} right-hand sides to be written on independent terminals, the sweep has {}",
                self.terminals.len()
            )));
        }
        // Terminals by hardness: more positive powers, then more dots, then
        // the powers themselves.
        let mut all: Vec<&Vec<i16>> = self
            .terminals
            .iter()
            .flat_map(|t| t.keys())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let key = |terminal: &[i16]| {
            let lines = terminal.iter().filter(|&&p| p > 0).count();
            let dots: i32 = terminal.iter().map(|&p| i32::from(p.max(0))).sum();
            let rank: i32 = terminal.iter().map(|&p| i32::from(-p.min(0))).sum();
            (lines, dots, rank)
        };
        all.sort_by(|a, b| key(b).cmp(&key(a)).then_with(|| b.cmp(a)));
        let position: HashMap<&Vec<i16>, usize> =
            all.iter().enumerate().map(|(i, t)| (*t, i)).collect();
        let dense = |terms: &Terminals| -> Vec<u64> {
            let mut row = vec![0u64; all.len()];
            for (powers, value) in terms {
                row[position[powers]] = *value;
            }
            row
        };
        let mulmod = |a: u64, b: u64| (u128::from(a) * u128::from(b) % u128::from(prime)) as u64;
        let inverse = |mut base: u64| {
            let (mut exponent, mut result) = (prime - 2, 1u64);
            while exponent > 0 {
                if exponent & 1 == 1 {
                    result = mulmod(result, base);
                }
                base = mulmod(base, base);
                exponent >>= 1;
            }
            result
        };
        // Reduced row echelon form of the null vectors, hardest first.
        let mut rows: Vec<(usize, Vec<u64>)> = Vec::new();
        for null in &self.terminals[count..] {
            let mut row = dense(null);
            for (pivot, other) in &rows {
                let value = row[*pivot];
                if value != 0 {
                    for (entry, o) in row.iter_mut().zip(other) {
                        *entry = (*entry + prime - mulmod(value, *o)) % prime;
                    }
                }
            }
            let Some(pivot) = row.iter().position(|&value| value != 0) else {
                continue;
            };
            let scale = inverse(row[pivot]);
            for entry in &mut row {
                *entry = mulmod(*entry, scale);
            }
            for (_, other) in &mut rows {
                let value = other[pivot];
                if value != 0 {
                    for (entry, r) in other.iter_mut().zip(&row) {
                        *entry = (*entry + prime - mulmod(value, *r)) % prime;
                    }
                }
            }
            rows.push((pivot, row));
        }
        let mut terminals = Vec::new();
        for rhs in &self.terminals[..count] {
            let mut row = dense(rhs);
            for (pivot, other) in &rows {
                let value = row[*pivot];
                if value != 0 {
                    for (entry, o) in row.iter_mut().zip(other) {
                        *entry = (*entry + prime - mulmod(value, *o)) % prime;
                    }
                }
            }
            terminals.push(
                row.iter()
                    .zip(&all)
                    .filter(|(value, _)| **value != 0)
                    .map(|(value, terminal)| ((*terminal).clone(), *value))
                    .collect(),
            );
        }
        let eliminated: HashSet<usize> = rows.iter().map(|(pivot, _)| *pivot).collect();
        Ok(Elimination {
            terminals,
            independent: all
                .iter()
                .enumerate()
                .filter(|(index, _)| !eliminated.contains(index))
                .map(|(_, terminal)| (*terminal).clone())
                .collect(),
            relations: rows.len(),
        })
    }
}

/// One right-hand side: the demand of a set of integrals.
pub type Demand = Vec<WeightedIntegral>;

/// A number of the family at the point: the derivative table of its
/// denominators (two families with the same one have the same relations).
pub(super) fn family_fingerprint(
    family: &IntegralFamily,
    point: &SweepPoint,
) -> Result<u64, SolverError> {
    let geometry = super::geometry::Geometry::new(family, point)?;
    let mut key = 0xCBF2_9CE4_8422_2325u64;
    let mut mix = |value: u64| {
        key = (key ^ value).wrapping_mul(0x0000_0100_0000_01B3);
        key ^= key >> 29;
    };
    mix(geometry.denominators() as u64);
    mix(geometry.components() as u64);
    for denominator in 0..geometry.denominators() {
        for component in 0..geometry.components() {
            for &(coordinate, value) in geometry.derivative(denominator, component) {
                mix(u64::from(coordinate));
                mix(point.arith().to_u64(value));
            }
            mix(u64::MAX);
        }
    }
    Ok(key)
}

/// State between levels, on disk.
#[derive(Serialize, Deserialize)]
struct Checkpoint {
    version: u32,
    prime: u64,
    /// The dimension at the point, and per right-hand side the number of terms
    /// and a checksum of its coefficients: a checkpoint is of exactly one
    /// request.
    dimension: u64,
    /// The family at this point, the top sector, the cut, the box rules and the
    /// null rows: the integrand of the certificate does not depend on them, so
    /// no other check sees a checkpoint of another family.
    family: u64,
    top: u64,
    cut: u64,
    rules: BoxRules,
    nulls: NullRows,
    /// Points and seed of the certificate (no points: off); the sums below are
    /// at these points.
    certificate: (u64, u64),
    request: Vec<(u64, u64)>,
    next_lines: u32,
    /// Values of the telescoped check: divergences, dropped integrals (per
    /// right-hand side and point).
    divergence: Vec<Vec<u64>>,
    dropped_sum: Vec<Vec<u64>>,
    /// `(sector, right-hand side, integral, coefficient)` per pending term.
    pending: Vec<(u64, u32, Vec<i16>, u64)>,
    terminals: Vec<Vec<(Vec<i16>, u64)>>,
    #[serde(with = "json_sectors")]
    sectors: Vec<SectorReport>,
    dropped: u64,
}

/// The sector reports of a checkpoint as JSON text inside the binary file: a report
/// leaves out what it does not have ([`SectorReport::series`]), which a binary
/// format without field names cannot read back.
mod json_sectors {
    use serde::{Deserialize, Deserializer, Serializer};

    use super::SectorReport;

    pub(super) fn serialize<S: Serializer>(
        sectors: &[SectorReport],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let text = serde_json::to_string(sectors).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&text)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<SectorReport>, D::Error> {
        let text = String::deserialize(deserializer)?;
        serde_json::from_str(&text).map_err(serde::de::Error::custom)
    }
}

/// Pending demand: per sector, per right-hand side, flat arrays.
type Pending = HashMap<u64, Vec<Bundle>>;

/// The number of a point and its demand on a sector, per right-hand side.
type PointDemand = (usize, Vec<Bundle>);

const SHARDS: usize = 64;
const _: () = assert!(SHARDS == 1 << 6);

/// The shard of the pending terms of a child sector: the high six bits of a 64-bit
/// multiplicative hash of the whole mask. (The low bits of a product depend only on
/// the low bits of the mask, the first six lines: most shards stayed empty.)
fn shard_of(mask: u64) -> usize {
    (mask.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize
}

/// Reduce the right-hand sides to terminals.
pub fn sweep(
    family: &IntegralFamily,
    point: &SweepPoint,
    demands: &[Demand],
    options: &SweepOptions,
) -> Result<SweepResult, SolverError> {
    let mut results = sweep_points(
        family,
        std::slice::from_ref(point),
        &[demands.to_vec()],
        options,
    )?;
    results
        .pop()
        .unwrap_or_else(|| Err(internal("no result of a sweep")))
}

/// Sweeps at several points of one prime side by side, with their own demands;
/// the points may differ in the dimension only:
/// the fields and the rows of a sector are made once for all points and
/// dropped after the sector, so the memory does not grow with the number of
/// sectors. A point that fails (a replay that is refused) does not stop the
/// others. Checkpoints are of a single point.
pub fn sweep_points(
    family: &IntegralFamily,
    points: &[SweepPoint],
    demands: &[Vec<Demand>],
    options: &SweepOptions,
) -> Result<Vec<Result<SweepResult, SolverError>>, SolverError> {
    let input = |message: &str| SolverError::InvalidInput(message.into());
    if points.len() != demands.len() {
        return Err(input("every point of a sweep needs its demands"));
    }
    if points
        .iter()
        .any(|point| point.prime() != points[0].prime())
    {
        return Err(input("the points of a sweep have different primes"));
    }
    // The fields and the rows are made once for all points.
    if points
        .iter()
        .any(|point| point.kinematics() != points[0].kinematics())
    {
        return Err(input(
            "the points of a sweep differ in a parameter other than the dimension",
        ));
    }
    if points.len() > 1 && options.checkpoints.is_some() {
        return Err(input("a checkpoint is of a single point"));
    }
    if let Some(series) = &options.series
        && let Some((_, demands)) = demands
            .iter()
            .enumerate()
            .find(|(_, demands)| demands.len() % series.orders.max(1) != 0)
    {
        return Err(SolverError::InvalidInput(format!(
            "a series sweep of {} orders has {} right-hand sides at a point: not a whole number of series",
            series.orders,
            demands.len()
        )));
    }
    if let Some(series) = &options.series
        && let Some(chunk) = series.chunk()
    {
        // (The options are checked by the sweep of the first chunk; an order chunk
        // of zero orders is refused here, where it would loop.)
        Shared::check_series(options)?;
        return sweep_in_chunks(family, points, demands, options, series, chunk);
    }
    if let (Some(series), Some(resume), [point], [demands]) =
        (&options.series, &options.resume, points, demands)
    {
        Shared::check_series(options)?;
        return Ok(vec![sweep_resumed(
            family, point, demands, options, series, resume,
        )?]);
    }
    let points: Vec<&SweepPoint> = points.iter().collect();
    let demands: Vec<&[Demand]> = demands.iter().map(Vec::as_slice).collect();
    let ids: Vec<usize> = (0..points.len()).collect();
    sweep_runs(family, &points, &demands, &ids, options, None)
}

/// A series sweep in chunks of `chunk` orders ([`SeriesOptions::chunk_orders`]):
/// the sweep of every chunk, with what the sectors keep between chunks, and the
/// terminals of all chunks put together.
fn sweep_in_chunks(
    family: &IntegralFamily,
    points: &[SweepPoint],
    demands: &[Vec<Demand>],
    options: &SweepOptions,
    series: &SeriesOptions,
    chunk: usize,
) -> Result<Vec<Result<SweepResult, SolverError>>, SolverError> {
    let orders = series.orders;
    let mut options = options.clone();
    // One cache for all chunks: the fields, rows, push tables and structures of
    // the first are those of the others.
    if options.cache.is_none() {
        options.cache = Some(Arc::new(SweepCache::new(
            family,
            SweepCacheOptions {
                keep_fields: true,
                ..SweepCacheOptions::default()
            },
        )?));
    }
    let mut results: Vec<Option<Result<SweepResult, SolverError>>> =
        (0..points.len()).map(|_| None).collect();
    let mut carry: HashMap<(usize, u64), Carry> = HashMap::new();
    let mut first = 0;
    while first < orders {
        let count = chunk.min(orders - first);
        // The points that have not failed, with the orders of this chunk.
        let ids: Vec<usize> = (0..points.len())
            .filter(|&id| !matches!(results[id], Some(Err(_))))
            .collect();
        if ids.is_empty() {
            break;
        }
        let own: Vec<Vec<Demand>> = ids
            .iter()
            .map(|&id| {
                demands[id]
                    .chunks(orders)
                    .flat_map(|series| series[first..first + count].iter().cloned())
                    .collect()
            })
            .collect();
        let own_points: Vec<&SweepPoint> = ids.iter().map(|&id| &points[id]).collect();
        let own_demands: Vec<&[Demand]> = own.iter().map(Vec::as_slice).collect();
        options.series = Some(SeriesOptions {
            orders: count,
            push_block_width: series.push_block_width,
            chunk_orders: None,
        });
        let chunks = Chunks {
            first,
            more: first + count < orders,
            carry: Mutex::new(std::mem::take(&mut carry)),
        };
        let parts = sweep_runs(
            family,
            &own_points,
            &own_demands,
            &ids,
            &options,
            Some(&chunks),
        )?;
        carry = chunks.carry.into_inner().expect("carry");
        for (&id, part) in ids.iter().zip(parts) {
            let entry = &mut results[id];
            match (part, entry.as_mut()) {
                (Err(error), _) => *entry = Some(Err(error)),
                (Ok(part), Some(Ok(total))) => total.join_chunk(part, first, count, orders),
                (Ok(part), _) => {
                    let rows = demands[id].len() + options.nulls.count * orders;
                    let mut total = SweepResult {
                        terminals: vec![Terminals::new(); rows],
                        sectors: Vec::new(),
                        seconds: 0.0,
                        processor_seconds: 0.0,
                        dropped: 0,
                        telescoped: false,
                    };
                    total.join_chunk(part, first, count, orders);
                    *entry = Some(Ok(total));
                }
            }
        }
        first += count;
    }
    Ok(results
        .into_iter()
        .map(|result| result.unwrap_or_else(|| Err(internal("a point without a result"))))
        .collect())
}

/// A series sweep of one point that extends the sweep that `resume` keeps for it, or
/// starts at order 0 ([`SweepOptions::resume`]).
fn sweep_resumed(
    family: &IntegralFamily,
    point: &SweepPoint,
    demands: &[Demand],
    options: &SweepOptions,
    series: &SeriesOptions,
    resume: &SeriesResume,
) -> Result<Result<SweepResult, SolverError>, SolverError> {
    let orders = series.orders;
    let key = resume_key(point, demands, options);
    let kept = resume.sweeps.lock().expect("resume").remove(&key);
    let mut options = options.clone();
    options.resume = None;
    // The sectors' orders 0 and 1 of the null rows are seeded in the first part.
    let least = if options.nulls.count > 0 { 2 } else { 1 };
    let start = kept.filter(|kept| {
        kept.orders < orders
            && kept.orders >= least
            && kept.prefix == prefix_digest(demands, orders, kept.orders)
    });
    let mut attempt = start.map(|kept| (kept.orders, kept.carry, kept.terminals));
    loop {
        let (first, carry, before) = attempt
            .take()
            .unwrap_or_else(|| (0, HashMap::new(), Vec::new()));
        let own: Vec<Demand> = demands
            .chunks(orders)
            .flat_map(|series| series[first..].iter().cloned())
            .collect();
        options.series = Some(SeriesOptions {
            orders: orders - first,
            push_block_width: series.push_block_width,
            chunk_orders: None,
        });
        let chunks = Chunks {
            first,
            more: true,
            carry: Mutex::new(carry),
        };
        let part = sweep_runs(
            family,
            &[point],
            &[own.as_slice()],
            &[0],
            &options,
            Some(&chunks),
        )?
        .pop()
        .unwrap_or_else(|| Err(internal("no result of a sweep")));
        let part = match part {
            // An extension that failed (a sector whose new orders need a larger box)
            // starts again at order 0; one that started there fails.
            Err(_) if first > 0 => continue,
            Err(error) => return Ok(Err(error)),
            Ok(part) => part,
        };
        let counter = if first > 0 {
            &resume.extended
        } else {
            &resume.started
        };
        counter.fetch_add(1, Ordering::Relaxed);
        // The terminals of all orders: those kept (`first` orders per series) and
        // those of this part.
        let count = orders - first;
        let mut terminals = vec![Terminals::new(); part.terminals.len() / count * orders];
        for (index, kept) in before.into_iter().enumerate() {
            terminals[index / first * orders + index % first] = kept;
        }
        let mut result = SweepResult {
            terminals,
            sectors: Vec::new(),
            seconds: 0.0,
            processor_seconds: 0.0,
            dropped: 0,
            telescoped: false,
        };
        result.join_chunk(part, first, count, orders);
        resume.sweeps.lock().expect("resume").insert(
            key,
            Resumed {
                orders,
                prefix: prefix_digest(demands, orders, orders),
                terminals: result.terminals.clone(),
                carry: chunks.carry.into_inner().expect("carry"),
            },
        );
        return Ok(Ok(result));
    }
}

/// What tells the sweeps of a [`SeriesResume`] apart: the point, the options that
/// change a terminal, and the order 0 of every series of the demands.
fn resume_key(point: &SweepPoint, demands: &[Demand], options: &SweepOptions) -> u64 {
    use std::hash::{Hash, Hasher};
    let orders = options.series.as_ref().map_or(1, |series| series.orders);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    point.prime().hash(&mut hasher);
    point.arith().to_u64(point.dimension()).hash(&mut hasher);
    point.kinematics().hash(&mut hasher);
    (demands.len() / orders.max(1)).hash(&mut hasher);
    for series in demands.chunks(orders.max(1)) {
        series[0].hash(&mut hasher);
    }
    let nulls = &options.nulls;
    format!(
        "{:?}",
        (
            (&options.top, options.min_lines, &options.rules),
            (&options.box_dots, &options.cut),
            (&options.class, &options.base_class),
            (options.learn, options.replay_relations, options.seed),
            (
                nulls.count,
                nulls.rows,
                nulls.seed_degree,
                nulls.everywhere,
                &nulls.dots
            ),
            options.fault,
            options
                .series
                .as_ref()
                .map(|series| series.push_block_width),
        )
    )
    .hash(&mut hasher);
    hasher.finish()
}

/// The digest of the orders below `first` of every series of `orders` orders.
fn prefix_digest(demands: &[Demand], orders: usize, first: usize) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    first.hash(&mut hasher);
    for series in demands.chunks(orders.max(1)) {
        series[..first.min(series.len())].hash(&mut hasher);
    }
    hasher.finish()
}

/// The sweep of points with their demands; `ids` number the points for what a
/// series sweep in chunks keeps between its chunks (`chunks`).
fn sweep_runs(
    family: &IntegralFamily,
    points: &[&SweepPoint],
    demands: &[&[Demand]],
    ids: &[usize],
    options: &SweepOptions,
    chunks: Option<&Chunks>,
) -> Result<Vec<Result<SweepResult, SolverError>>, SolverError> {
    let shared = Shared::new(family, options, chunks)?;
    let mut runs: Vec<Run<'_>> = points
        .iter()
        .zip(demands)
        .zip(ids)
        .map(|((point, demands), &id)| Run::start(&shared, point, demands, id))
        .collect::<Result<_, _>>()?;
    let candidates = match options.prefetch_fields && options.workers > 1 {
        true => prefetch_candidates(&shared, &runs)?,
        false => Vec::new(),
    };
    if candidates.is_empty() {
        with_threads(options.workers, || levels(&shared, &mut runs, None))?;
    } else {
        prefetched_levels(&shared, &mut runs, &candidates)?;
    }
    Ok(runs.into_iter().map(|run| run.finish(&shared)).collect())
}

/// The levels of a sweep with the fields of `candidates` made ahead
/// (`super::prefetch`): the level loop is installed in a pool of the sweep's own, and
/// only then does a helper thread outside the pool inject one job per sector, which
/// the workers take when they have nothing else to do. Handed fields that no sector
/// took are dropped at the end.
fn prefetched_levels(
    shared: &Shared<'_>,
    runs: &mut [Run<'_>],
    candidates: &[u64],
) -> Result<(), SolverError> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(shared.options.workers)
        .build()
        .map_err(|error| SolverError::InvalidInput(format!("thread pool: {error}")))?;
    let prefetch = Prefetch::new(candidates);
    let point = runs[0].point;
    let installed = std::sync::Barrier::new(2);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            installed.wait();
            pool.in_place_scope(|jobs| {
                for &mask in candidates {
                    let prefetch = &prefetch;
                    jobs.spawn(move |_| {
                        let mut kept = false;
                        let made = prefetch.run(mask, || {
                            let Some(using) = shared.cache.prefetch_use(point, mask) else {
                                return;
                            };
                            let lines = lines_of(mask, shared.slots);
                            if let Ok(fields) =
                                fields_of(&shared.cache, shared.family, point, &lines)
                            {
                                if using == PrefetchUse::Handed {
                                    shared.cache.hand(point, mask, fields);
                                }
                                kept = true;
                            }
                        });
                        shared.cache.count_prefetch(made && kept, false);
                    });
                }
            });
        });
        // The jobs that have not started return at once after the levels, also
        // when a level panics.
        struct Stop<'a>(&'a Prefetch);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.stop();
            }
        }
        let stop = Stop(&prefetch);
        let result = pool.install(|| {
            installed.wait();
            levels(shared, runs, Some(&prefetch))
        });
        drop(stop);
        result
    });
    shared.cache.drop_handed(point);
    result
}

/// The sectors whose fields a prefetch job may make: those below the sweep's first
/// level that do not vanish, under the sectors with a demand (and the lattice of the
/// null rows, and the sectors whose multipliers continue into this chunk), most lines
/// first.
fn prefetch_candidates(shared: &Shared<'_>, runs: &[Run<'_>]) -> Result<Vec<u64>, SolverError> {
    let first = runs.iter().map(|run| run.start).max().unwrap_or(0);
    let mut roots: Vec<u64> = runs
        .iter()
        .flat_map(|run| run.pending.keys().copied())
        .chain(shared.lattice.iter().copied())
        .collect();
    if let Some(chunks) = shared.chunks {
        roots.extend(
            chunks
                .carry
                .lock()
                .expect("carry")
                .keys()
                .map(|(_, mask)| *mask),
        );
    }
    roots.sort_by_key(|&mask| (std::cmp::Reverse(mask.count_ones()), mask));
    roots.dedup();
    let mut seen = HashSet::new();
    let mut list = Vec::new();
    for root in roots {
        // A root under one seen before: all its sectors were seen with it.
        if seen.contains(&root) {
            continue;
        }
        let mut mask = root;
        loop {
            if seen.insert(mask) {
                let lines = mask.count_ones() as usize;
                if lines >= shared.options.min_lines.max(1)
                    && lines < first
                    && !shared.vanishes(mask)?
                {
                    list.push(mask);
                }
            }
            if mask == 0 {
                break;
            }
            mask = (mask - 1) & root;
        }
    }
    list.sort_by_key(|&mask| (std::cmp::Reverse(mask.count_ones()), mask));
    Ok(list)
}

/// The lines of a mask.
fn lines_of(mask: u64, slots: usize) -> Vec<usize> {
    (0..slots).filter(|slot| mask >> slot & 1 == 1).collect()
}

/// The levels of a sweep, top down: per level the sectors in parallel, then the
/// end of the level per point.
fn levels(
    shared: &Shared<'_>,
    runs: &mut [Run<'_>],
    prefetch: Option<&Prefetch>,
) -> Result<(), SolverError> {
    let options = shared.options;
    let top = runs.iter().map(|run| run.start).max().unwrap_or(0);
    for lines in (options.min_lines..=top).rev() {
        let mut work: BTreeMap<u64, Vec<PointDemand>> = BTreeMap::new();
        for (index, run) in runs.iter_mut().enumerate() {
            for (mask, demand) in run.take_level(shared, lines) {
                work.entry(mask).or_default().push((index, demand));
            }
        }
        if work.is_empty() {
            continue;
        }
        let work: Vec<_> = work.into_iter().collect();
        let all: &[Run<'_>] = runs;
        work.par_iter().for_each(|(mask, list)| {
            let runs = all;
            let tables = match Tables::new(shared, runs, *mask, list, prefetch) {
                Ok(tables) => tables,
                Err(error) => {
                    for (index, _) in list {
                        runs[*index].fail(match &error {
                            SolverError::InvalidInput(message) => {
                                SolverError::InvalidInput(message.clone())
                            }
                            SolverError::Certification(message) => {
                                SolverError::Certification(message.clone())
                            }
                            error => SolverError::Certification(error.to_string()),
                        });
                    }
                    return;
                }
            };
            list.par_iter().zip(&tables.plans).enumerate().for_each(
                |(position, ((index, _), plan))| {
                    let run = &runs[*index];
                    let Some(plan) = plan.as_ref().filter(|_| !run.has_failed()) else {
                        return;
                    };
                    let result = run.sector(shared, &tables, plan, position == 0);
                    if let Err(error) = result {
                        run.fail(error);
                    }
                },
            );
        });
        for run in runs.iter_mut() {
            if !run.has_failed()
                && let Err(error) = run.end_level(shared, lines)
            {
                run.fail(error);
            }
        }
    }
    Ok(())
}

/// What a sector of a series sweep in chunks of orders keeps from one chunk to
/// the next: its box, its structure and the multipliers of the last order.
struct Carry {
    /// The demanded degree and the largest powers of the sector's first chunk:
    /// the box of every later one.
    degree: usize,
    maxima: Vec<i16>,
    structure: Arc<SectorStructure>,
    box_rank: usize,
    /// The number of the slots of the multipliers.
    fingerprint: u64,
    /// Per demand: the multipliers of the last order of the chunk; empty when
    /// they are all zero.
    last: Vec<Vec<Fe>>,
}

/// The chunk of orders that a series sweep in chunks is at, and what its
/// sectors keep, by point and sector.
struct Chunks {
    /// First order of the chunk.
    first: usize,
    /// Whether further chunks follow.
    more: bool,
    carry: Mutex<HashMap<(usize, u64), Carry>>,
}

impl Chunks {
    /// The box of a sector of a point: demanded degree, largest powers and
    /// structure of its first chunk.
    fn pinned(&self, id: usize, mask: u64) -> Option<(usize, Vec<i16>, Arc<SectorStructure>)> {
        let carry = self.carry.lock().expect("carry");
        carry
            .get(&(id, mask))
            .map(|carry| (carry.degree, carry.maxima.clone(), carry.structure.clone()))
    }

    /// The sectors of a point with this many lines whose multipliers continue.
    fn continued(&self, id: usize, lines: usize) -> Vec<u64> {
        let carry = self.carry.lock().expect("carry");
        carry
            .iter()
            .filter(|((own, mask), carry)| {
                *own == id
                    && mask.count_ones() as usize == lines
                    && carry.last.iter().any(|last| !last.is_empty())
            })
            .map(|((_, mask), _)| *mask)
            .collect()
    }
}

/// What all points of a sweep share.
struct Shared<'a> {
    family: &'a IntegralFamily,
    options: &'a SweepOptions,
    slots: usize,
    cache: Arc<SweepCache>,
    top: u64,
    cut: u64,
    /// With null rows everywhere: every sector.
    lattice: Vec<u64>,
    /// A series sweep in chunks of orders: the chunk.
    chunks: Option<&'a Chunks>,
}

impl<'a> Shared<'a> {
    fn new(
        family: &'a IntegralFamily,
        options: &'a SweepOptions,
        chunks: Option<&'a Chunks>,
    ) -> Result<Self, SolverError> {
        let input = |message: String| SolverError::InvalidInput(message);
        let slots = family.denominator_count();
        if !options.cut.is_empty() && options.certificate.is_some() {
            return Err(input(
                "a sweep with a cut has no certificate: the integrand identity needs every term"
                    .into(),
            ));
        }
        Self::check_series(options)?;
        if let Some(dir) = &options.checkpoints {
            std::fs::create_dir_all(dir)
                .map_err(|e| input(format!("checkpoint directory: {e}")))?;
        }
        let mut top = 0u64;
        for &line in &options.top {
            if line >= slots || top >> line & 1 == 1 {
                return Err(input("the top lines are not distinct slots".into()));
            }
            top |= 1 << line;
        }
        let mut cut = 0u64;
        for &line in &options.cut {
            if line >= slots || top >> line & 1 == 0 {
                return Err(input("a cut line is not a line of the top sector".into()));
            }
            cut |= 1 << line;
        }
        let cache = match &options.cache {
            Some(cache) => cache.clone(),
            None => Arc::new(SweepCache::new(family, SweepCacheOptions::default())?),
        };
        let lattice = if options.nulls.everywhere && options.nulls.count > 0 {
            sectors(options, &cache)?
        } else {
            Vec::new()
        };
        Ok(Self {
            family,
            options,
            slots,
            cache,
            top,
            cut,
            lattice,
            chunks,
        })
    }

    /// The options of a series sweep that it refuses.
    fn check_series(options: &SweepOptions) -> Result<(), SolverError> {
        if let Some(series) = &options.series {
            let refusal = if series.orders == 0 {
                Some("needs at least one order")
            } else if series.push_block_width == 0 {
                Some("needs a push block width of at least one")
            } else if series.chunk_orders == Some(0) {
                Some("needs chunks of at least one order")
            } else if options.certificate.is_some() {
                Some("has no certificate (it is of a point, not of a series)")
            } else if options.nulls.count > 0 && series.chunk().is_some_and(|chunk| chunk < 2) {
                // The null rows' orders 0 and 1 are seeded in the first chunk.
                Some("with null rows needs chunks of at least two orders")
            } else if options.checkpoints.is_some() {
                // Gate P1: a checkpoint holds the pending terms of values (one per
                // right-hand side), not of series; in chunks or in one, a series sweep
                // starts again.
                Some("has no checkpoints")
            } else {
                None
            };
            if let Some(refusal) = refusal {
                return Err(SolverError::InvalidInput(format!(
                    "a series sweep {refusal}"
                )));
            }
        }
        Ok(())
    }

    /// The name of the structures of a sector and its dotted lines, without the degree.
    fn structure_name(&self, mask: u64, dotted: &[(usize, usize)]) -> String {
        format!("{}{}", self.options.class, structure_name(mask, dotted))
    }

    /// The structure of the smallest box that holds a demanded degree, of the base
    /// class or of the own one, with the name it was found under.
    fn known_structure(
        &self,
        mask: u64,
        dotted: &[(usize, usize)],
        demanded: usize,
        lowest: usize,
        lines: usize,
    ) -> Result<Option<(String, Arc<SectorStructure>)>, SolverError> {
        let options = self.options;
        let wanted = |degree: usize| {
            let rank = match (options.nulls.count, options.nulls.everywhere) {
                (0, _) | (_, false) => demanded,
                (_, true) => demanded.max(options.nulls.seed_degree + degree),
            };
            (rank + options.rules.rank_margin(lines)).max(degree)
        };
        let classes = options.base_class.iter().chain([&options.class]);
        for class in classes {
            let stem = format!("{class}{}", structure_name(mask, dotted));
            let Some(found) = self.cache.structure(&stem, wanted(lowest))? else {
                continue;
            };
            // Its fields may have another degree, with which a larger box is wanted.
            let degree = found.field_degree as usize;
            let found = match found.rank as usize >= wanted(degree) {
                true => Some(found),
                false => self.cache.structure(&stem, wanted(degree))?,
            };
            // Where there is learning, not a box whose learn started from a larger
            // rank: the smaller one is learned beside it.
            let found = found.filter(|found| {
                !(options.learn && found.started_above(wanted(found.field_degree as usize)))
            });
            if let Some(found) = found {
                return Ok(Some((stem, found)));
            }
        }
        Ok(None)
    }

    /// Whether the integrals of a sector are zero: scaleless, or without a cut
    /// line.
    fn vanishes(&self, mask: u64) -> Result<bool, SolverError> {
        Ok(mask & self.cut != self.cut || self.cache.is_zero(mask)?)
    }
}

/// What one sector needs, shared by the points of a sweep: made before the
/// points run in parallel, dropped after the sector.
struct Tables {
    mask: u64,
    lines: Vec<usize>,
    /// Per point of the sector; `None` for a point that failed.
    plans: Vec<Option<SectorPlan>>,
    field_seconds: f64,
    table_seconds: f64,
}

/// The box of a sector for one demand.
struct SectorPlan {
    layout: Arc<Layout>,
    /// Per right-hand side, in this layout.
    demand: Vec<Vec<Fe>>,
    /// Demanded degree, without the null rows.
    degree: usize,
    /// Largest powers (per slot), the null rows included.
    maxima: Vec<i16>,
    dotted: Vec<(usize, usize)>,
    /// A structure whose box holds the demand, with the name it was found under.
    known: Option<(String, Arc<SectorStructure>)>,
    fit: Fit,
}

/// What depends on the degree of the fields.
#[derive(Clone)]
struct Fit {
    fields: Arc<TangentFields>,
    /// Demanded degree, the null rows included.
    rank: usize,
    /// Largest degree of the seeds of null rows.
    seeds: Option<usize>,
    /// Degree of the box that a fresh run starts from.
    wanted: usize,
    tables: Arc<SectorTables>,
}

/// Fields and rows of one sector, by degree and box.
struct Known {
    fields: BTreeMap<usize, Arc<TangentFields>>,
    tables: HashMap<TableKey, Arc<SectorTables>>,
}

impl Tables {
    fn new(
        shared: &Shared<'_>,
        runs: &[Run<'_>],
        mask: u64,
        list: &[PointDemand],
        prefetch: Option<&Prefetch>,
    ) -> Result<Self, SolverError> {
        let lines = lines_of(mask, shared.slots);
        let started = Instant::now();
        let point = runs[list[0].0].point;
        // A prefetch job that makes these fields is waited for; one that has not
        // started does not run. Fields that a job handed over are taken as they are.
        if let Some(prefetch) = prefetch
            && prefetch.claim(mask)
        {
            shared.cache.count_prefetch(false, true);
        }
        let fields = match prefetch.and_then(|_| shared.cache.take_handed(point, mask)) {
            Some(fields) => fields,
            None => fields_of(&shared.cache, shared.family, point, &lines)?,
        };
        let field_seconds = started.elapsed().as_secs_f64();
        let started = Instant::now();
        let mut known = Known {
            fields: [(fields.degree(), fields)].into(),
            tables: HashMap::new(),
        };
        let plans = list
            .iter()
            .map(|(index, demand)| {
                let run = &runs[*index];
                run.plan(shared, mask, &lines, demand, &mut known)
                    .map_err(|error| run.fail(error))
                    .ok()
            })
            .collect();
        Ok(Self {
            mask,
            lines,
            plans,
            field_seconds,
            table_seconds: started.elapsed().as_secs_f64(),
        })
    }
}

/// What the sectors of one level add up, for one point.
struct Level {
    shards: Vec<Mutex<Pending>>,
    out: Mutex<Vec<(Vec<Terminals>, SectorReport)>>,
    divergence: Mutex<Vec<Vec<Fe>>>,
    dropped: Mutex<Vec<Vec<Fe>>>,
    count: AtomicUsize,
}

/// The sweep at one point.
struct Run<'a> {
    point: &'a SweepPoint,
    /// The number of the point (for what a series sweep in chunks keeps).
    id: usize,
    slots: usize,
    demands: &'a [Demand],
    /// Right-hand sides, the nulls included.
    rhs: usize,
    started: Instant,
    family_key: u64,
    request: (u64, Vec<(u64, u64)>),
    shape: Arc<SweepShape>,
    context: Option<CertificateContext>,
    checks: usize,
    /// Most lines of a sector that is left.
    start: usize,
    pending: Pending,
    dropped: u64,
    terminals: Vec<Terminals>,
    reports: Vec<SectorReport>,
    /// Per right-hand side (the nulls excluded) and point of the certificate.
    divergence_sum: Vec<Vec<Fe>>,
    dropped_sum: Vec<Vec<Fe>>,
    level: Level,
    cpu: AtomicU64,
    failed: Mutex<Option<SolverError>>,
}

impl<'a> Run<'a> {
    fn start(
        shared: &Shared<'_>,
        point: &'a SweepPoint,
        demands: &'a [Demand],
        id: usize,
    ) -> Result<Self, SolverError> {
        let started = Instant::now();
        let options = shared.options;
        let input = |message: String| SolverError::InvalidInput(message);
        let slots = shared.slots;
        let everywhere = !shared.lattice.is_empty();
        if demands.is_empty() && !everywhere {
            return Err(input("a sweep needs a demand".into()));
        }
        // A series sweep (T6): every right-hand side, a null one too, is `orders` of them.
        let orders = options.series.as_ref().map_or(1, |series| series.orders);
        if !demands.len().is_multiple_of(orders) {
            return Err(input(format!(
                "a series sweep of {orders} orders has {} right-hand sides",
                demands.len()
            )));
        }
        let rhs = demands.len() + options.nulls.count * orders;
        let family_key = match &options.checkpoints {
            Some(_) => family_fingerprint(shared.family, point)?,
            None => 0,
        };
        let prime = point.prime();
        let mut request = (
            point.arith().to_u64(point.dimension()),
            demands
                .iter()
                .map(|demand| {
                    let sum = demand.iter().fold(0u64, |sum, (integral, coefficient)| {
                        let mut own = *coefficient;
                        for (slot, &power) in integral.iter().enumerate() {
                            own = own
                                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                                .wrapping_add((power as u64).rotate_left(slot as u32));
                        }
                        sum.wrapping_add(own)
                    });
                    (demand.len() as u64, sum)
                })
                .collect::<Vec<_>>(),
        );
        // (After the demands, so that a checkpoint is of these boxes.)
        for &(line, power) in &options.box_dots {
            request.1.push((u64::MAX - line as u64, power as u64));
        }
        if let Some((integral, _)) = demands
            .iter()
            .flatten()
            .find(|(integral, _)| integral.len() != slots)
        {
            return Err(input(format!(
                "a demand integral has {} powers, not {slots}",
                integral.len()
            )));
        }
        if everywhere && options.nulls.dots.iter().any(|&(line, _)| line >= slots) {
            return Err(input("a dotted line of the null rows is no slot".into()));
        }
        if options.box_dots.iter().any(|&(line, _)| line >= slots) {
            return Err(input("a dotted line of the boxes is no slot".into()));
        }
        let shape = shared.cache.shape().clone();
        let base = demands.len();
        let context = options
            .certificate
            .as_ref()
            .map(|certificate| CertificateContext::new(shared.family, point, certificate))
            .transpose()?;
        let checks = context.as_ref().map_or(0, CertificateContext::points);
        let zero = point.arith().zero();
        let resumed = match &options.checkpoints {
            Some(dir) => read_checkpoint(
                dir,
                &CheckpointKey {
                    prime,
                    request: &request,
                    family: family_key,
                    top: shared.top,
                    cut: shared.cut,
                    options,
                },
            )?,
            None => None,
        };
        let mut run = Self {
            point,
            id,
            slots,
            demands,
            rhs,
            started,
            family_key,
            request,
            shape,
            context,
            checks,
            start: shared.top.count_ones() as usize,
            pending: HashMap::new(),
            dropped: 0,
            terminals: vec![Terminals::new(); rhs],
            reports: Vec::new(),
            divergence_sum: vec![vec![zero; checks]; base],
            dropped_sum: vec![vec![zero; checks]; base],
            level: Level::new(zero, checks, base),
            cpu: AtomicU64::new(0),
            failed: Mutex::new(None),
        };
        match resumed {
            Some(checkpoint) => run.resume(checkpoint)?,
            None => run.distribute(shared)?,
        }
        Ok(run)
    }

    /// The state of a checkpoint.
    fn resume(&mut self, checkpoint: Checkpoint) -> Result<(), SolverError> {
        let arith = self.point.arith();
        self.start = checkpoint.next_lines as usize;
        self.dropped = checkpoint.dropped;
        for (own, stored) in [
            (&mut self.divergence_sum, &checkpoint.divergence),
            (&mut self.dropped_sum, &checkpoint.dropped_sum),
        ] {
            for (row, values) in own.iter_mut().zip(stored) {
                for (entry, value) in row.iter_mut().zip(values) {
                    *entry = arith.from_u64(*value);
                }
            }
        }
        self.reports = checkpoint.sectors;
        for (index, list) in checkpoint.terminals.into_iter().enumerate() {
            self.terminals[index] = list.into_iter().collect();
        }
        let mut lists: HashMap<u64, Vec<PlacedTerm>> = HashMap::new();
        for (mask, index, integral, value) in checkpoint.pending {
            lists
                .entry(mask)
                .or_default()
                .push((index as usize, integral, value));
        }
        self.place_lists(lists)
    }

    /// Put integrals into the pending arrays of their sectors.
    fn place_lists(&mut self, lists: HashMap<u64, Vec<PlacedTerm>>) -> Result<(), SolverError> {
        for (mask, list) in lists {
            // One layout per sector: with the largest powers of its integrals.
            let mut largest = vec![1i16; self.slots];
            for (_, integral, _) in &list {
                for (entry, &power) in largest.iter_mut().zip(integral) {
                    *entry = (*entry).max(power);
                }
            }
            let layout = self.shape.layout(mask, &dotted_lines(&largest))?;
            let mut arrays = vec![Vec::new(); self.rhs];
            for (index, integral, value) in &list {
                place(
                    self.point,
                    &self.shape,
                    &layout,
                    &mut arrays[*index],
                    integral,
                    *value,
                )?;
            }
            let bundles = self
                .pending
                .entry(mask)
                .or_insert_with(|| vec![Bundle::new(); self.rhs]);
            for (bundle, array) in bundles.iter_mut().zip(arrays) {
                if !array.is_empty() {
                    add_to_bundle(self.point.arith(), bundle, &layout, array);
                }
            }
        }
        Ok(())
    }

    /// Distribute the demand over its sectors.
    fn distribute(&mut self, shared: &Shared<'_>) -> Result<(), SolverError> {
        let mut lists: HashMap<u64, Vec<PlacedTerm>> = HashMap::new();
        for (index, demand) in self.demands.iter().enumerate() {
            for (integral, coefficient) in demand {
                let mask = sector_mask(integral, shared.top)?;
                if integral.iter().filter(|&&power| power > 1).count() > MAX_DOTTED {
                    return Err(SolverError::InvalidInput(format!(
                        "the integral {integral:?} has more than {MAX_DOTTED} dotted lines"
                    )));
                }
                if shared.vanishes(mask)? {
                    self.dropped += 1;
                    if let Some(context) = &self.context {
                        add_integrand(
                            self.point,
                            context,
                            &mut self.dropped_sum[index],
                            integral,
                            *coefficient,
                        )?;
                    }
                    continue;
                }
                lists.entry(mask).or_default().push((
                    index,
                    integral.clone(),
                    *coefficient % self.point.prime(),
                ));
            }
        }
        self.place_lists(lists)
    }

    fn has_failed(&self) -> bool {
        self.failed.lock().expect("failure").is_some()
    }

    /// Keep the first error.
    fn fail(&self, error: SolverError) {
        self.failed.lock().expect("failure").get_or_insert(error);
    }

    /// The sectors of a level with their demands.
    fn take_level(&mut self, shared: &Shared<'_>, lines: usize) -> Vec<(u64, Vec<Bundle>)> {
        if lines > self.start || self.has_failed() {
            return Vec::new();
        }
        // A series sweep in chunks: also the sectors whose multipliers continue
        // into this chunk, with or without a demand in it.
        let continued = shared
            .chunks
            .map_or_else(Vec::new, |chunks| chunks.continued(self.id, lines));
        let masks: BTreeSet<u64> = self
            .pending
            .keys()
            .chain(&shared.lattice)
            .chain(&continued)
            .copied()
            .filter(|mask| mask.count_ones() as usize == lines)
            .collect();
        masks
            .into_iter()
            .map(|mask| {
                let mut demand = self.pending.remove(&mask).unwrap_or_default();
                demand.resize(self.rhs, Bundle::new());
                (mask, demand)
            })
            .collect()
    }

    /// The box of a sector and the rows on it. The fields have the lowest degree
    /// that has any, or the degree of the sector's structure.
    fn plan(
        &self,
        shared: &Shared<'_>,
        mask: u64,
        lines: &[usize],
        bundles: &[Bundle],
        known: &mut Known,
    ) -> Result<SectorPlan, SolverError> {
        let options = shared.options;
        let arith = self.point.arith();
        // Demanded degree and powers.
        let mut degree = 0usize;
        let mut maxima = vec![0i16; shared.slots];
        for (layout, array) in bundles.iter().flatten() {
            layout.measure(arith, array, &mut maxima, &mut degree);
        }
        for &(line, power) in &options.box_dots {
            if mask >> line & 1 == 1 {
                maxima[line] = maxima[line].max(power as i16);
            }
        }
        let nulls = &options.nulls;
        if nulls.count > 0 && nulls.everywhere {
            for &(line, power) in &nulls.dots {
                if mask >> line & 1 == 1 {
                    maxima[line] = maxima[line].max(power as i16);
                }
            }
        }
        // A later chunk of a series sweep in chunks: the box and the structure of
        // the sector's first chunk, which must hold this chunk's demand.
        let pinned = shared
            .chunks
            .and_then(|chunks| chunks.pinned(self.id, mask));
        if let Some((pinned_degree, pinned_maxima, _)) = &pinned {
            if degree > *pinned_degree
                || maxima
                    .iter()
                    .zip(pinned_maxima)
                    .any(|(power, pinned)| power > pinned)
            {
                return Err(SolverError::InvalidInput(format!(
                    "the orders from {} on of a series sweep in chunks demand a larger box of sector {mask:#x} than its first chunk: sweep in one chunk",
                    shared.chunks.map_or(0, |chunks| chunks.first)
                )));
            }
            degree = *pinned_degree;
            maxima.clone_from(pinned_maxima);
        }
        let layout = self.shape.layout(mask, &dotted_lines(&maxima))?;
        let demand = bundles
            .iter()
            .map(|bundle| unite(arith, bundle, &layout))
            .collect::<Result<_, _>>()?;
        let dot_margin = options.rules.dot_margin(lines.len()) as i16;
        let dotted: Vec<(usize, usize)> = lines
            .iter()
            .filter(|&&line| maxima[line] > 1)
            .map(|&line| (line, (maxima[line] + dot_margin) as usize))
            .collect();
        let lowest = known.fields.values().next().cloned();
        let lowest = lowest.ok_or_else(|| internal("a sector without fields"))?;
        let found = match pinned {
            Some((_, _, structure)) => Ok(Some((shared.structure_name(mask, &dotted), structure))),
            None => shared.known_structure(mask, &dotted, degree, lowest.degree(), lines.len()),
        };
        // A structure that cannot be used is learned again, if there is learning.
        let found = match found {
            Err(error) if options.learn && is_refusal(&error) => None,
            found => found?,
        };
        let learned = found
            .as_ref()
            .map(|(_, structure)| structure.field_degree as usize);
        let fields = match learned {
            Some(own) if own != lowest.degree() => match known.fields.get(&own) {
                Some(fields) => fields.clone(),
                None => {
                    let fields = shared.cache.fields(shared.family, self.point, lines, own)?;
                    known.fields.insert(own, fields.clone());
                    fields
                }
            },
            _ => lowest,
        };
        let fit = self.fit(
            shared,
            mask,
            lines,
            fields,
            degree,
            &dotted,
            &mut known.tables,
        )?;
        Ok(SectorPlan {
            layout,
            demand,
            degree,
            maxima,
            dotted,
            known: found,
            fit,
        })
    }

    /// The box and the rows for these fields.
    #[allow(clippy::too_many_arguments)]
    fn fit(
        &self,
        shared: &Shared<'_>,
        mask: u64,
        lines: &[usize],
        fields: Arc<TangentFields>,
        demanded: usize,
        dotted: &[(usize, usize)],
        known: &mut HashMap<TableKey, Arc<SectorTables>>,
    ) -> Result<Fit, SolverError> {
        let options = shared.options;
        let degree = fields.degree();
        // Null rows: the largest degree of their seeds. They enlarge the box
        // only when they are wanted in every sector.
        let nulls = &options.nulls;
        let mut rank = demanded;
        let seeds = match (nulls.count, nulls.everywhere) {
            (0, _) => None,
            (_, true) => {
                rank = rank.max(nulls.seed_degree + degree);
                Some(nulls.seed_degree)
            }
            (_, false) => rank
                .checked_sub(degree)
                .map(|limit| limit.min(nulls.seed_degree)),
        };
        let wanted = (rank + options.rules.rank_margin(lines.len())).max(degree);
        // Without a certificate, terms in vanishing sectors are not even made.
        let key = TableKey {
            kinematics: self.point.kinematics(),
            mask,
            degree,
            dotted: dotted.to_vec(),
            cut: options.cut.clone(),
            filtered: self.context.is_none(),
        };
        let tables = match known.get(&key) {
            Some(tables) => tables.clone(),
            None => {
                let bx = SectorBox::new(shared.slots, lines, dotted, degree, None)?;
                let tables =
                    shared
                        .cache
                        .tables(key.clone(), self.point, &fields, &bx, &|mask| {
                            shared.vanishes(mask)
                        })?;
                known.insert(key, tables.clone());
                tables
            }
        };
        Ok(Fit {
            fields,
            rank,
            seeds,
            wanted,
            tables,
        })
    }

    /// Reduce the demand of one sector and hand its pinched terms down.
    /// `first`: the point whose report gets the shared seconds.
    fn sector(
        &self,
        shared: &Shared<'_>,
        tables: &Tables,
        plan: &SectorPlan,
        first: bool,
    ) -> Result<(), SolverError> {
        let (point, rhs, base, checks) = (self.point, self.rhs, self.demands.len(), self.checks);
        let zero = point.arith().zero();
        let mut sector = process(shared, self, tables, plan)?;
        if first {
            sector.report.field_seconds = tables.field_seconds;
            sector.report.table_seconds = tables.table_seconds;
            sector.processor += tables.field_seconds + tables.table_seconds;
        }
        let mut own_divergence = vec![vec![zero; checks]; base];
        for (own, totals) in own_divergence.iter_mut().zip(&sector.divergence) {
            for (entry, value) in own.iter_mut().zip(totals) {
                *entry = *value;
            }
        }
        let mut own_dropped = vec![vec![zero; checks]; base];
        let shard = |child: u64| {
            self.level.shards[shard_of(child)]
                .lock()
                .expect("push shard")
        };
        for (index, integral, value) in &sector.extra {
            let child = sector_mask(integral, shared.top)?;
            if shared.vanishes(child)? {
                continue;
            }
            let layout = self.shape.layout(child, &plan.dotted)?;
            let mut array = Vec::new();
            place(point, &self.shape, &layout, &mut array, integral, *value)?;
            let mut map = shard(child);
            let bundles = map.entry(child).or_insert_with(|| vec![Bundle::new(); rhs]);
            add_to_bundle(point.arith(), &mut bundles[*index], &layout, array);
        }
        if let Some(fault) = shared.options.fault {
            put_fault(point, fault, &mut sector.reductions);
        }
        for (index, reduction) in sector.reductions.iter_mut().enumerate() {
            for (layout, array) in std::mem::take(&mut reduction.children) {
                let child = layout.mask;
                if shared.vanishes(child)? {
                    let mut failed = None;
                    let mut count = 0;
                    layout.visit(point.arith(), &array, |powers, value| {
                        count += 1;
                        if index < base
                            && let Some(context) = &self.context
                        {
                            let integral: Vec<i16> = powers[..shared.slots]
                                .iter()
                                .map(|&p| i16::from(p))
                                .collect();
                            let sums = &mut own_dropped[index];
                            let value = point.arith().to_u64(value);
                            if let Err(error) =
                                add_integrand(point, context, sums, &integral, value)
                            {
                                failed = Some(error);
                            }
                        }
                    });
                    if let Some(error) = failed {
                        return Err(error);
                    }
                    self.level.count.fetch_add(count, Ordering::Relaxed);
                    continue;
                }
                let mut map = shard(child);
                let bundles = map.entry(child).or_insert_with(|| vec![Bundle::new(); rhs]);
                add_to_bundle(point.arith(), &mut bundles[index], &layout, array);
            }
        }
        self.cpu
            .fetch_add((sector.processor * 1e3) as u64, Ordering::Relaxed);
        add_sums(point, &self.level.divergence, &own_divergence);
        add_sums(point, &self.level.dropped, &own_dropped);
        let mut own = vec![Terminals::new(); rhs];
        for (terminals, reduction) in own.iter_mut().zip(&mut sector.reductions) {
            *terminals = std::mem::take(&mut reduction.masters).into_iter().collect();
        }
        self.level
            .out
            .lock()
            .expect("output")
            .push((own, sector.report));
        Ok(())
    }

    /// Add up what the sectors of a level gave.
    fn end_level(&mut self, shared: &Shared<'_>, lines: usize) -> Result<(), SolverError> {
        if lines > self.start {
            return Ok(());
        }
        let arith = self.point.arith();
        let prime = self.point.prime();
        let empty = Level::new(arith.zero(), self.checks, self.demands.len());
        let level = std::mem::replace(&mut self.level, empty);
        for shard in level.shards {
            for (mask, bundles) in shard.into_inner().expect("push shard") {
                let target = self
                    .pending
                    .entry(mask)
                    .or_insert_with(|| vec![Bundle::new(); self.rhs]);
                for (own, bundle) in target.iter_mut().zip(bundles) {
                    for (layout, array) in bundle {
                        add_to_bundle(arith, own, &layout, array);
                    }
                }
            }
        }
        self.dropped += level.count.load(Ordering::Relaxed) as u64;
        for (sums, own) in [
            (&mut self.divergence_sum, level.divergence),
            (&mut self.dropped_sum, level.dropped),
        ] {
            for (row, values) in sums.iter_mut().zip(own.into_inner().expect("sums")) {
                for (entry, value) in row.iter_mut().zip(values) {
                    *entry = arith.add(*entry, value);
                }
            }
        }
        let mut out = level.out.into_inner().expect("output");
        out.sort_by(|(_, a), (_, b)| a.lines.cmp(&b.lines));
        for (own, report) in out {
            for (terminals, map) in self.terminals.iter_mut().zip(own) {
                for (integral, value) in map {
                    let entry = terminals.entry(integral).or_insert(0);
                    *entry = ((u128::from(*entry) + u128::from(value)) % u128::from(prime)) as u64;
                }
            }
            self.reports.push(report);
        }
        for map in &mut self.terminals {
            map.retain(|_, value| *value != 0);
        }
        if std::env::var_os("RUSTRED_SWEEP_PROGRESS").is_some() {
            let here = || self.reports.iter().filter(|r| r.lines.len() == lines);
            let slowest = here().map(|r| r.solve_seconds).fold(0.0, f64::max);
            eprintln!(
                "[sweep] {lines} lines: {} sectors done, {:.0} s, slowest solve {slowest:.1} s, {} terminals, {} dropped",
                here().count(),
                self.started.elapsed().as_secs_f64(),
                self.terminals.first().map_or(0, BTreeMap::len),
                self.dropped
            );
        }
        match &shared.options.checkpoints {
            Some(dir) => self.checkpoint(shared, dir, lines),
            None => Ok(()),
        }
    }

    fn checkpoint(&self, shared: &Shared<'_>, dir: &Path, lines: usize) -> Result<(), SolverError> {
        let options = shared.options;
        let mut pending = Vec::new();
        for (&mask, bundles) in &self.pending {
            for (index, (layout, array)) in bundles
                .iter()
                .enumerate()
                .flat_map(|(index, bundle)| bundle.iter().map(move |entry| (index, entry)))
            {
                for (integral, value) in layout.list(&self.shape, self.point.arith(), array) {
                    pending.push((mask, index as u32, integral, value));
                }
            }
        }
        write_checkpoint(
            dir,
            &Checkpoint {
                version: SWEEP_VERSION,
                prime: self.point.prime(),
                dimension: self.request.0,
                family: self.family_key,
                top: shared.top,
                cut: shared.cut,
                rules: options.rules.clone(),
                nulls: options.nulls.clone(),
                certificate: certificate_key(options),
                request: self.request.1.clone(),
                next_lines: (lines - 1) as u32,
                pending,
                terminals: self
                    .terminals
                    .iter()
                    .map(|map| map.iter().map(|(k, v)| (k.clone(), *v)).collect())
                    .collect(),
                sectors: self.reports.clone(),
                dropped: self.dropped,
                divergence: to_u64(self.point, &self.divergence_sum),
                dropped_sum: to_u64(self.point, &self.dropped_sum),
            },
        )
    }

    /// The result, after the telescoped check.
    fn finish(self, shared: &Shared<'_>) -> Result<SweepResult, SolverError> {
        if let Some(error) = self.failed.into_inner().expect("failure") {
            return Err(error);
        }
        if let Some(mask) = self.pending.keys().next() {
            return Err(internal(&format!(
                "a sector with fewer than {} lines (bits {mask:#x}) is not swept",
                shared.options.min_lines
            )));
        }
        if let Some(context) = &self.context {
            let arith = self.point.arith();
            for (index, demand) in self.demands.iter().enumerate() {
                for slot in 0..self.checks {
                    let mut left = arith.zero();
                    for (integral, coefficient) in demand {
                        let value = context.integrand(self.point, slot, integral)?;
                        left = arith.add_mul(left, value, arith.from_u64(*coefficient));
                    }
                    for (integral, coefficient) in &self.terminals[index] {
                        let value = context.integrand(self.point, slot, integral)?;
                        left = arith.sub_mul(left, value, arith.from_u64(*coefficient));
                    }
                    left = arith.sub(left, self.dropped_sum[index][slot]);
                    left = arith.sub(left, self.divergence_sum[index][slot]);
                    if !arith.is_zero(left) {
                        return Err(SolverError::Certification(format!(
                            "the telescoped sum of right-hand side {index} does not vanish at random point {slot}: a push was lost, doubled or misrouted, or a terminal is wrong"
                        )));
                    }
                }
            }
        }
        Ok(SweepResult {
            terminals: self.terminals,
            sectors: self.reports,
            seconds: self.started.elapsed().as_secs_f64(),
            processor_seconds: self.cpu.load(Ordering::Relaxed) as f64 / 1e3,
            dropped: self.dropped as usize,
            telescoped: self.context.is_some(),
        })
    }
}

impl Level {
    fn new(zero: Fe, checks: usize, base: usize) -> Self {
        Self {
            shards: (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect(),
            out: Mutex::new(Vec::new()),
            divergence: Mutex::new(vec![vec![zero; checks]; base]),
            dropped: Mutex::new(vec![vec![zero; checks]; base]),
            count: AtomicUsize::new(0),
        }
    }
}

/// The sectors of a sweep that do not vanish (bits of their lines), from the
/// most lines down.
pub(super) fn sectors(options: &SweepOptions, cache: &SweepCache) -> Result<Vec<u64>, SolverError> {
    let bits = |lines: &[usize]| lines.iter().fold(0u64, |mask, &line| mask | 1 << line);
    let (top, cut) = (bits(&options.top), bits(&options.cut));
    let mut list = Vec::new();
    let mut mask = top;
    while mask != 0 {
        if mask & cut == cut
            && mask.count_ones() as usize >= options.min_lines
            && !cache.is_zero(mask)?
        {
            list.push(mask);
        }
        mask = (mask - 1) & top;
    }
    list.sort_by_key(|&mask| (std::cmp::Reverse(mask.count_ones()), mask));
    Ok(list)
}

/// The notes of a structure: how it came about, and what it cost.
fn notes(
    options: &SweepOptions,
    learned: &LearnedSector,
    seconds: f64,
) -> BTreeMap<SectionTag, Vec<u8>> {
    let provenance = serde_json::json!({
        "class": options.class,
        "box_dots": options.box_dots,
        "nulls": options.nulls.count,
        "cut": options.cut,
    });
    let cost = serde_json::json!({
        "columns": learned.report().columns,
        "seconds": seconds,
    });
    [
        (SECTION_PROVENANCE, provenance.to_string().into_bytes()),
        (SECTION_COST, cost.to_string().into_bytes()),
    ]
    .into()
}

/// The fields of a sector: of the lowest degree that has any.
pub(super) fn fields_of(
    cache: &SweepCache,
    family: &IntegralFamily,
    point: &SweepPoint,
    lines: &[usize],
) -> Result<Arc<TangentFields>, SolverError> {
    for degree in FIELD_DEGREES {
        let fields = cache.fields(family, point, lines, degree)?;
        if fields.action_rank() > 0 {
            return Ok(fields);
        }
    }
    Err(SolverError::Certification(format!(
        "no tangent field of degree 2 or 3 for lines {lines:?}"
    )))
}

/// The fields of the next degree that has any, above those of a sector.
fn next_fields(
    cache: &SweepCache,
    family: &IntegralFamily,
    point: &SweepPoint,
    lines: &[usize],
    fields: &TangentFields,
) -> Result<Option<Arc<TangentFields>>, SolverError> {
    for degree in fields.degree() + 1..=*FIELD_DEGREES.end() {
        let next = cache.fields(family, point, lines, degree)?;
        if next.action_rank() > 0 {
            return Ok(Some(next));
        }
    }
    Ok(None)
}

/// Add the integrand of an integral (times its coefficient) to the sums at the
/// random points.
fn add_integrand(
    point: &SweepPoint,
    context: &CertificateContext,
    sums: &mut [Fe],
    integral: &[i16],
    coefficient: u64,
) -> Result<(), SolverError> {
    let arith = point.arith();
    for (slot, sum) in sums.iter_mut().enumerate() {
        let value = context.integrand(point, slot, integral)?;
        *sum = arith.add_mul(*sum, value, arith.from_u64(coefficient));
    }
    Ok(())
}

/// Add the sums of one sector to those of its level.
fn add_sums(point: &SweepPoint, total: &Mutex<Vec<Vec<Fe>>>, own: &[Vec<Fe>]) {
    let arith = point.arith();
    let mut total = total.lock().expect("sums");
    for (left, right) in total.iter_mut().zip(own) {
        for (a, b) in left.iter_mut().zip(right) {
            *a = arith.add(*a, *b);
        }
    }
}

/// Canonical residues of sums.
fn to_u64(point: &SweepPoint, sums: &[Vec<Fe>]) -> Vec<Vec<u64>> {
    sums.iter()
        .map(|row| {
            row.iter()
                .map(|&value| point.arith().to_u64(value))
                .collect()
        })
        .collect()
}

fn internal(what: &str) -> SolverError {
    SolverError::Certification(format!("internal: {what}"))
}

/// A right-hand side, an integral and its coefficient.
type PlacedTerm = (usize, Vec<i16>, u64);

/// The lines with a power above one.
fn dotted_lines(largest: &[i16]) -> Vec<(usize, usize)> {
    largest
        .iter()
        .enumerate()
        .filter(|&(_, &power)| power > 1)
        .map(|(line, &power)| (line, power as usize))
        .collect()
}

/// Add an integral to an array of its sector.
fn place(
    point: &SweepPoint,
    shape: &SweepShape,
    layout: &Layout,
    array: &mut Vec<Fe>,
    integral: &[i16],
    value: u64,
) -> Result<(), SolverError> {
    let arith = point.arith();
    let position = layout.place(shape, integral).ok_or_else(|| {
        SolverError::InvalidInput(format!("the integral {integral:?} is out of range"))
    })?;
    if position >= array.len() {
        let degree: i32 = integral.iter().map(|&p| i32::from(-p.min(0))).sum();
        array.resize(layout.length(degree as usize), arith.zero());
    }
    array[position] = arith.add(array[position], arith.from_u64(value));
    Ok(())
}

/// Change the seventh pushed integral of a sector.
fn put_fault(point: &SweepPoint, fault: SweepFault, reductions: &mut [FlatReduction]) {
    let arith = point.arith();
    let entry = reductions
        .iter_mut()
        .flat_map(|reduction| reduction.children.iter_mut())
        .flat_map(|(_, array)| array.iter_mut())
        .filter(|value| !arith.is_zero(**value))
        .nth(6);
    if let Some(value) = entry {
        *value = match fault {
            SweepFault::LostPush => arith.zero(),
            SweepFault::DoubledPush => arith.add(*value, *value),
            SweepFault::ChangedPush => arith.add(*value, arith.one()),
            // Put into the null rows where they are made.
            SweepFault::ChangedNullRow => *value,
        };
    }
}

/// The sector of an integral (bits of the lines with positive power). A positive
/// power outside the top lines is an error.
fn sector_mask(integral: &[i16], top: u64) -> Result<u64, SolverError> {
    let mut mask = 0u64;
    for (slot, &power) in integral.iter().enumerate() {
        if power > 0 {
            mask |= 1 << slot;
        }
    }
    if mask & !top != 0 {
        return Err(SolverError::InvalidInput(format!(
            "an integral has a positive power outside the top sector: {integral:?}"
        )));
    }
    Ok(mask)
}

/// What one sector produced.
struct SectorOutput {
    reductions: Vec<FlatReduction>,
    /// Per right-hand side: the divergences at the random points.
    divergence: Vec<Vec<Fe>>,
    /// Terms of injected relations in the sectors below: `(right-hand side,
    /// integral, coefficient)`.
    extra: Vec<(usize, Vec<i16>, u64)>,
    report: SectorReport,
    processor: f64,
}

/// Solve and reduce one sector.
fn process(
    shared: &Shared<'_>,
    run: &Run<'_>,
    common: &Tables,
    plan: &SectorPlan,
) -> Result<SectorOutput, SolverError> {
    let (options, cache, slots) = (shared.options, &shared.cache, shared.slots);
    let (point, shape, context) = (run.point, &run.shape, run.context.as_ref());
    let (mask, lines) = (common.mask, &common.lines);
    let SectorPlan {
        layout,
        demand,
        degree,
        maxima,
        dotted,
        known,
        fit,
    } = plan;
    let mut fit = fit.clone();
    let arith = point.arith();
    let base = run.demands.len();
    let nulls = &options.nulls;
    let started = Instant::now();
    let boxed = |rank: usize| SectorBox::new(slots, lines, dotted, rank, None);
    let solve_started = Instant::now();
    let name = shared.structure_name(mask, dotted);
    let mut replayed = false;
    let mut enlarged = 0usize;
    let mut sector = None;
    let mut box_rank = 0;
    // Free integrals within the demanded degrees of a degree that counts as too
    // high for a local master.
    let open_columns = |sector: &LearnedSector, rank: usize| -> usize {
        sector
            .report()
            .free_by_level
            .iter()
            .filter(|((degree, _), _)| *degree > MAX_MASTER_RANK && *degree <= rank)
            .map(|(_, columns)| *columns)
            .sum()
    };
    // Those that the demand leaves as local masters. (The null rows do not decide
    // how large a box is.)
    let left_masters = |sector: &LearnedSector, fit: &Fit| -> Result<usize, SolverError> {
        let mut left: HashSet<Vec<i16>> = HashSet::new();
        // A series sweep (T6): the box is decided on order 0, the demand at the point.
        let every = options.series.as_ref().map_or(1, |series| series.orders);
        for array in demand[..base]
            .iter()
            .enumerate()
            .filter(|(index, array)| index % every == 0 && !array.is_empty())
            .map(|(_, array)| array)
        {
            let reduction = sector.reduce_flat(layout, array, &fit.tables.plan, false)?;
            left.extend(
                reduction
                    .masters
                    .into_iter()
                    .map(|(powers, _)| powers)
                    .filter(|powers| numerator_degree(powers) > MAX_MASTER_RANK),
            );
        }
        Ok(left.len())
    };
    // A known structure is used when its box holds the demand with the margin
    // of the rules, as the box of a fresh run would. A run that learns uses a
    // box that is open at the demanded degrees only when a fresh run would keep
    // it as well, and no box whose learn started from a larger rank than this one
    // would: it learns the smaller box beside it (a value pays for the size of its
    // boxes). A run that does not learn replays the larger box and says so.
    let usable = |structure: &SectorStructure| {
        structure.rank as usize >= fit.wanted
            && !(options.learn && structure.started_above(fit.wanted))
    };
    let mut larger = false;
    // A series sweep in chunks of orders: what the sector kept from the chunk
    // before, and the structure that it is solved with (kept for the next chunk).
    let carry = shared
        .chunks
        .and_then(|chunks| chunks.carry.lock().expect("carry").remove(&(run.id, mask)));
    let mut solved_with: Option<Arc<SectorStructure>> = None;
    if let (Some(carry), Some((_, structure))) = (&carry, known.as_ref()) {
        // A later chunk: the box and the elimination of the first, replayed at
        // the same point, without the choices of a box.
        box_rank = carry.box_rank;
        sector = Some(LearnedSector::replay_with(
            structure,
            &fit.tables.templates,
            &fit.fields,
            point,
            &boxed(box_rank)?,
            &learn_options(options),
            options.replay_relations,
        )?);
        replayed = true;
        solved_with = Some(structure.clone());
    } else if let Some((found_as, structure)) = known.as_ref().filter(|(_, s)| usable(s)) {
        larger = structure.started_above(fit.wanted);
        box_rank = structure.rank as usize;
        let replay = LearnedSector::replay_with(
            structure,
            &fit.tables.templates,
            &fit.fields,
            point,
            &boxed(box_rank)?,
            &learn_options(options),
            options.replay_relations,
        );
        match replay {
            // A structure of other fields or rules: learned again and replaced. It is
            // forgotten under the name it was found under (the base class's, perhaps),
            // so that the next lookup finds the new one.
            Err(error) if options.learn && is_refusal(&error) => {
                cache.forget_structure(found_as, box_rank);
            }
            replay => {
                let replay = replay?;
                let last = fit.fields.degree() == *FIELD_DEGREES.end();
                if !options.learn
                    || open_columns(&replay, fit.rank) == 0
                    || (last && box_rank > fit.wanted)
                    || left_masters(&replay, &fit)? == 0
                {
                    replayed = true;
                    sector = Some(replay);
                    solved_with = Some(structure.clone());
                }
            }
        }
    }
    if sector.is_none() {
        if !options.learn {
            return Err(SolverError::InvalidInput(format!(
                "no structure of degree {} for {name}",
                fit.wanted
            )));
        }
        let lowest = fit.fields.degree();
        let mut before: Option<usize> = None;
        let mut attempt = 0;
        loop {
            let full = fit.wanted + attempt;
            if full > MAX_POWER {
                return Err(internal("a box beyond the largest degree"));
            }
            let learned = LearnedSector::learn_with(
                &fit.tables.templates,
                &fit.fields,
                point,
                &boxed(full)?,
                &learn_options(options),
            )?;
            let open = open_columns(&learned, fit.rank);
            // A larger box that closes less than half of what was open does not
            // help. What counts then is what the demand leaves.
            let slow = before.is_some_and(|before| 2 * open > before);
            let last = attempt == MAX_EXTRA_MARGIN || slow;
            let closed = open == 0
                || ((last || fit.fields.degree() > lowest) && left_masters(&learned, &fit)? == 0);
            if !closed && !last {
                before = Some(open);
                attempt += 1;
                continue;
            }
            // The fields of the next degree contain those of this one (times a
            // coordinate), and close no less.
            if !closed
                && let Some(next) = next_fields(cache, shared.family, point, lines, &fit.fields)?
            {
                let none = &mut HashMap::new();
                fit = run.fit(shared, mask, lines, next, *degree, dotted, none)?;
                (before, attempt) = (None, 0);
                continue;
            }
            box_rank = full;
            enlarged = attempt;
            let mut structure = learned.structure();
            structure.chosen = BoxChoice {
                rank_margin: options.rules.rank_margin(lines.len()) as u32,
                dot_margin: options.rules.dot_margin(lines.len()) as u32,
                start: fit.wanted as u32,
            };
            structure.notes = notes(options, &learned, solve_started.elapsed().as_secs_f64());
            solved_with = Some(cache.keep_structure(&name, structure)?);
            sector = Some(learned);
            break;
        }
    }
    let Fit {
        fields,
        rank: _,
        seeds,
        wanted: _,
        tables,
    } = &fit;
    let seeds = *seeds;
    let sector = sector.ok_or_else(|| internal("no local solve"))?;
    let solve_seconds = solve_started.elapsed().as_secs_f64();
    // Random relations of the sector for the null right-hand sides.
    let mut extra = Vec::new();
    let mut own: Vec<Cow<'_, [Fe]>> = demand
        .iter()
        .map(|array| Cow::Borrowed(&array[..]))
        .collect();
    if let (Some(series), Some(seed_degree)) = (&options.series, seeds) {
        let rows1 = tables.templates.dimension_rows(arith);
        let rows = SeriesNulls {
            sector: &sector,
            mask,
            maxima,
            seed_degree,
            rows1: &rows1,
            base,
            orders: series.orders,
            first: shared.chunks.map_or(0, |chunks| chunks.first),
        };
        rows.seed(options, point, shape, layout, &mut own, &mut extra)?;
    } else if let Some(seed_degree) = seeds {
        let mut random = rand::rngs::StdRng::seed_from_u64(options.seed ^ mask.rotate_left(17));
        // Every null row with the relations it is made of: checked at the level of the
        // integrand like a reduction (no masters, no pushes).
        let mut null_rows: Vec<(Demand, SectorReduction)> = Vec::new();
        for (index, array) in own.iter_mut().enumerate().skip(base) {
            let mut sum: BTreeMap<Vec<i16>, Fe> = BTreeMap::new();
            let mut multipliers = Vec::with_capacity(nulls.rows);
            for _ in 0..nulls.rows {
                // One number whatever the prime is: the relations that follow are the
                // same at every point.
                let weight = arith.from_u64(1 + random.random::<u64>() % (point.prime() - 1));
                let (terms, mut multiplier) =
                    sector.random_relation(&mut random, seed_degree, maxima);
                for (integral, value) in terms {
                    let entry = sum.entry(integral).or_insert_with(|| arith.zero());
                    *entry = arith.add_mul(*entry, arith.from_u64(value), weight);
                }
                multiplier.weight = arith.to_u64(weight);
                multipliers.push(multiplier);
            }
            if options.fault == Some(SweepFault::ChangedNullRow)
                && index == base
                && let Some(entry) = sum.values_mut().next()
            {
                *entry = arith.add(*entry, arith.one());
            }
            if context.is_some() {
                let row: Demand = sum
                    .iter()
                    .filter(|(_, value)| !arith.is_zero(**value))
                    .map(|(integral, value)| (integral.clone(), arith.to_u64(*value)))
                    .collect();
                let relations = SectorReduction {
                    multipliers,
                    ..SectorReduction::default()
                };
                null_rows.push((row, relations));
            }
            let mut here = array.to_mut().clone();
            for (integral, value) in sum {
                if arith.is_zero(value) {
                    continue;
                }
                let value = arith.to_u64(value);
                if sector_mask(&integral, u64::MAX)? == mask {
                    place(point, shape, layout, &mut here, &integral, value)?;
                } else {
                    extra.push((index, integral, value));
                }
            }
            *array = Cow::Owned(here);
        }
        if let Some(context) = context
            && !null_rows.is_empty()
        {
            let pairs: Vec<(&[WeightedIntegral], &SectorReduction)> = null_rows
                .iter()
                .map(|(row, relations)| (row.as_slice(), relations))
                .collect();
            context.check(point, fields, &pairs)?;
        }
    }
    // Reductions, each certified.
    let mut reductions = Vec::with_capacity(demand.len());
    let reduce_started = Instant::now();
    let mut certificate_seconds = 0.0;
    let mut certified = 0;
    let mut series_report: Option<SeriesReport> = None;
    if let Some(series) = &options.series {
        // One elimination at the point (d0); every order an application of it.
        let rows1 = tables.templates.dimension_rows(arith);
        let slots = sector.series_slots();
        let before = match carry {
            Some(carry) if carry.fingerprint != slots.fingerprint() => {
                return Err(SolverError::Certification(format!(
                    "the elimination of sector {mask:#x} differs between the chunks of a series sweep"
                )));
            }
            Some(carry) => carry.last,
            None => Vec::new(),
        };
        let mut report = SeriesReport {
            first_order: shared.chunks.map_or(0, |chunks| chunks.first),
            orders: series.orders,
            push_block_width: series.push_block_width.min(series.orders),
            slots: slots.len(),
            ..SeriesReport::default()
        };
        let mut last: Vec<Vec<Fe>> = Vec::with_capacity(own.len() / series.orders);
        for (index, orders) in own.chunks(series.orders).enumerate() {
            let start = before.get(index).filter(|lam| !lam.is_empty());
            let empty = start.is_none()
                && orders
                    .iter()
                    .all(|array| array.iter().all(|&value| arith.is_zero(value)));
            if empty {
                reductions.extend(orders.iter().map(|_| FlatReduction::default()));
                last.push(Vec::new());
                continue;
            }
            let orders: Vec<&[Fe]> = orders.iter().map(|array| &array[..]).collect();
            let (list, lam, stats) = sector.reduce_series(
                layout,
                &orders,
                &tables.plan,
                &rows1,
                &slots,
                series.push_block_width,
                start.map(Vec::as_slice),
            )?;
            report.correction_seconds += stats.correction_seconds;
            report.adjoint_seconds += stats.adjoint_seconds;
            report.push_seconds += stats.push_seconds;
            report.correction_terms += stats.correction_terms;
            report.adjoint_events += stats.adjoint_events;
            report.adjoint_terms += stats.adjoint_terms;
            report.used += stats.used;
            report.push_terms += stats.push_terms;
            reductions.extend(list);
            let zero = lam.iter().all(|&value| arith.is_zero(value));
            last.push(if zero { Vec::new() } else { lam });
        }
        if let Some(chunks) = shared.chunks.filter(|chunks| chunks.more) {
            let structure =
                solved_with.ok_or_else(|| internal("a sector solved without a structure"))?;
            chunks.carry.lock().expect("carry").insert(
                (run.id, mask),
                Carry {
                    degree: *degree,
                    maxima: maxima.clone(),
                    structure,
                    box_rank,
                    fingerprint: slots.fingerprint(),
                    last,
                },
            );
        }
        series_report = Some(report);
    } else {
        for array in &own {
            reductions.push(sector.reduce_flat(layout, array, &tables.plan, context.is_some())?);
        }
    }
    let mut divergence = vec![Vec::new(); own.len()];
    if let Some(context) = context {
        let check = Instant::now();
        let mut lists: Vec<(usize, Demand, SectorReduction)> = Vec::new();
        for (index, (array, reduction)) in own.iter().zip(&mut reductions).enumerate() {
            if array.is_empty() {
                continue;
            }
            let mut pushes = Vec::new();
            for (child, values) in &reduction.children {
                pushes.extend(child.list(shape, arith, values));
            }
            lists.push((
                index,
                layout.list(shape, arith, array),
                SectorReduction {
                    masters: reduction.masters.clone(),
                    pushes,
                    pinched_terms: reduction.pinched_terms,
                    relations: reduction.relations,
                    multipliers: std::mem::take(&mut reduction.multipliers),
                },
            ));
        }
        let pairs: Vec<(&[WeightedIntegral], &SectorReduction)> = lists
            .iter()
            .map(|(_, list, reduction)| (list.as_slice(), reduction))
            .collect();
        certified = pairs.len();
        for ((index, _, _), values) in lists.iter().zip(context.check(point, fields, &pairs)?) {
            divergence[*index] = values;
        }
        certificate_seconds = check.elapsed().as_secs_f64();
    }
    let reduce_seconds = reduce_started.elapsed().as_secs_f64();
    let masters = reductions
        .iter()
        .flat_map(|r| r.masters.iter().map(|(p, _)| p.clone()))
        .collect::<HashSet<_>>()
        .len();
    let report = SectorReport {
        lines: lines.clone(),
        replayed,
        rank: box_rank,
        states: sector.sector().state_count(),
        columns: sector.report().columns,
        fields: fields.action_rank(),
        masters,
        pushed: reductions
            .iter()
            .flat_map(|r| &r.children)
            .map(|(_, array)| array.iter().filter(|&&value| !arith.is_zero(value)).count())
            .sum(),
        certified,
        enlarged,
        larger: larger && replayed,
        open: reductions[..base]
            .iter()
            .flat_map(|reduction| &reduction.masters)
            .any(|(powers, _)| numerator_degree(powers) > MAX_MASTER_RANK),
        field_degree: fields.degree(),
        front: sector.report().front,
        pinched_terms: reductions.iter().map(|r| r.pinched_terms).sum(),
        field_seconds: 0.0,
        table_seconds: 0.0,
        solve_seconds,
        block_seconds: sector.seconds().blocks,
        front_seconds: sector.seconds().fronts,
        check_seconds: sector.seconds().checks,
        reduce_seconds,
        adjoint_seconds: reductions.iter().map(|r| r.adjoint_seconds).sum(),
        push_seconds: reductions.iter().map(|r| r.push_seconds).sum(),
        certificate_seconds,
        series: series_report,
    };
    Ok(SectorOutput {
        reductions,
        divergence,
        extra,
        report,
        processor: started.elapsed().as_secs_f64(),
    })
}

/// T6 batch 2: the null right-hand sides of a series sweep. Null `m` is
/// `own[base + m * orders + k]` (order `k`): the same random relations as the scalar
/// sweep at the point make order 0, their dimension parts order 1
/// ([`LearnedSector::random_relation_series`]); the rows have no higher order. Terms of
/// other sectors go to `extra`, as in the scalar sweep.
struct SeriesNulls<'a> {
    sector: &'a LearnedSector,
    mask: u64,
    maxima: &'a [i16],
    seed_degree: usize,
    rows1: &'a super::rows::Rows,
    base: usize,
    orders: usize,
    /// The first order of the chunk: the rows are seeded in the first chunk only
    /// (which holds orders 0 and 1, [`SeriesOptions::chunk_orders`]).
    first: usize,
}

impl SeriesNulls<'_> {
    fn seed(
        &self,
        options: &SweepOptions,
        point: &SweepPoint,
        shape: &SweepShape,
        layout: &Layout,
        own: &mut [Cow<'_, [Fe]>],
        extra: &mut Vec<(usize, Vec<i16>, u64)>,
    ) -> Result<(), SolverError> {
        if self.first > 0 {
            return Ok(());
        }
        let arith = point.arith();
        let nulls = &options.nulls;
        let mut random =
            rand::rngs::StdRng::seed_from_u64(options.seed ^ self.mask.rotate_left(17));
        for null in 0..nulls.count {
            let mut sums: [BTreeMap<Vec<i16>, Fe>; 2] = Default::default();
            for _ in 0..nulls.rows {
                // The weight and the relation are drawn as in the scalar sweep.
                let weight = arith.from_u64(1 + random.random::<u64>() % (point.prime() - 1));
                let (order0, order1, _) = self.sector.random_relation_series(
                    &mut random,
                    self.seed_degree,
                    self.maxima,
                    self.rows1,
                )?;
                for (sum, terms) in sums.iter_mut().zip([order0, order1]) {
                    for (integral, value) in terms {
                        let entry = sum.entry(integral).or_insert_with(|| arith.zero());
                        *entry = arith.add_mul(*entry, arith.from_u64(value), weight);
                    }
                }
            }
            if options.fault == Some(SweepFault::ChangedNullRow)
                && null == 0
                && let Some(entry) = sums[0].values_mut().next()
            {
                *entry = arith.add(*entry, arith.one());
            }
            for (order, sum) in sums.into_iter().enumerate().take(self.orders) {
                let index = self.base + null * self.orders + order;
                let here = own[index].to_mut();
                for (integral, value) in sum {
                    if arith.is_zero(value) {
                        continue;
                    }
                    let value = arith.to_u64(value);
                    if sector_mask(&integral, u64::MAX)? == self.mask {
                        place(point, shape, layout, here, &integral, value)?;
                    } else {
                        extra.push((index, integral, value));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Options of the local solve: the threads of the sweep's pool.
fn learn_options(options: &SweepOptions) -> LearnOptions {
    LearnOptions {
        workers: 0,
        seed: options.seed,
        ..LearnOptions::default()
    }
}

/// The degree of the numerator of an integral.
fn numerator_degree(powers: &[i16]) -> usize {
    powers
        .iter()
        .map(|&power| usize::from(power.min(0).unsigned_abs()))
        .sum()
}

/// File name of a structure: the sector and its dotted lines.
fn structure_name(mask: u64, dotted: &[(usize, usize)]) -> String {
    let tail: String = dotted
        .iter()
        .map(|(line, power)| format!("_{line}x{power}"))
        .collect();
    format!("sector-{mask:x}{tail}")
}

fn checkpoint_path(dir: &Path) -> PathBuf {
    dir.join("sweep-checkpoint.bin")
}

fn write_checkpoint(dir: &Path, checkpoint: &Checkpoint) -> Result<(), SolverError> {
    let bytes = bincode::serde::encode_to_vec(checkpoint, bincode::config::standard())
        .map_err(|error| SolverError::InvalidInput(format!("checkpoint: {error}")))?;
    write_atomic(&checkpoint_path(dir), &bytes)
}

/// What a checkpoint must agree with.
struct CheckpointKey<'a> {
    prime: u64,
    request: &'a (u64, Vec<(u64, u64)>),
    family: u64,
    top: u64,
    cut: u64,
    options: &'a SweepOptions,
}

/// Points and seed of the certificate.
fn certificate_key(options: &SweepOptions) -> (u64, u64) {
    options.certificate.as_ref().map_or((0, 0), |certificate| {
        (certificate.points as u64, certificate.seed)
    })
}

/// The checkpoint of a previous run of the same sweep; one of another sweep is
/// an error that names the difference.
fn read_checkpoint(dir: &Path, key: &CheckpointKey<'_>) -> Result<Option<Checkpoint>, SolverError> {
    let bytes = match std::fs::read(checkpoint_path(dir)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SolverError::InvalidInput(format!("checkpoint: {error}"))),
    };
    // The version first: the rest of the file depends on it.
    let version = bincode::serde::decode_from_slice::<u32, _>(&bytes, bincode::config::standard())
        .map(|(version, _)| version)
        .map_err(|error| SolverError::InvalidInput(format!("checkpoint: {error}")))?;
    if version != SWEEP_VERSION {
        return Err(SolverError::InvalidInput(format!(
            "the checkpoint is of version {version}, expected {SWEEP_VERSION}"
        )));
    }
    let (checkpoint, used): (Checkpoint, usize) =
        bincode::serde::decode_from_slice(&bytes, bincode::config::standard())
            .map_err(|error| SolverError::InvalidInput(format!("checkpoint: {error}")))?;
    let other = |what: &str| {
        Err(SolverError::InvalidInput(format!(
            "the checkpoint is of another sweep ({what}): use another directory"
        )))
    };
    if used != bytes.len() {
        return Err(SolverError::InvalidInput(
            "checkpoint: bytes after its end".into(),
        ));
    }
    if checkpoint.prime != key.prime || checkpoint.dimension != key.request.0 {
        return other("another prime or dimension");
    }
    if checkpoint.family != key.family {
        return other("another family");
    }
    if checkpoint.top != key.top {
        return other("another top sector");
    }
    if checkpoint.cut != key.cut {
        return other("another cut");
    }
    if checkpoint.rules != key.options.rules {
        return other("other box rules");
    }
    if checkpoint.request != key.request.1 {
        return other("another demand");
    }
    if checkpoint.nulls != key.options.nulls {
        return other("other null right-hand sides");
    }
    let certificate = certificate_key(key.options);
    if checkpoint.certificate != certificate {
        return Err(SolverError::InvalidInput(format!(
            "the checkpoint was written with {} certificate points (seed {}), this sweep has {} (seed {}): the sums of the telescoped check are at those points; resume with the same certificate or start again in another directory",
            checkpoint.certificate.0, checkpoint.certificate.1, certificate.0, certificate.1
        )));
    }
    Ok(Some(checkpoint))
}

#[cfg(test)]
mod tests {
    use super::{SHARDS, shard_of};

    /// The sectors of one level differ in their high lines too: those that agree
    /// in their first six lines still spread over the shards (the old hash put
    /// them all into one).
    #[test]
    fn shards_spread_sectors_that_share_their_first_lines() {
        let mut used = [0usize; SHARDS];
        // All sectors of 12 of the lines 6..24 (lines 0..6 fixed), a level of a
        // 24-line family.
        let mut count = 0;
        for high in 0u64..(1 << 18) {
            if high.count_ones() == 12 {
                used[shard_of(0b10_1101 | (high << 6))] += 1;
                count += 1;
            }
        }
        let fullest = *used.iter().max().unwrap();
        assert!(used.iter().all(|&n| n > 0), "an empty shard: {used:?}");
        assert!(
            fullest * SHARDS < 2 * count,
            "a shard with {fullest} of {count} sectors"
        );
    }
}
