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
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rand::{Rng, SeedableRng};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::family::IntegralFamily;

use super::super::SolverError;
use super::boxes::{BoxRules, MAX_POWER, SectorBox};
use super::cache::{SweepCache, SweepCacheOptions, TableKey, write_atomic};
use super::certificate::{CertificateContext, CertificateOptions};
use super::fields::TangentFields;
use super::flat::{SweepShape, add_array};
use super::local::{FlatReduction, LearnOptions, LearnedSector, SectorReduction, WeightedIntegral};
use super::point::{Fe, SweepPoint};
use super::rows::IsZero;

/// Version of the sweep's files (checkpoints, structure names).
pub const SWEEP_VERSION: u32 = 2;

/// Largest degree of the numerator of a free column that counts as a local
/// master; a free column of a higher degree within the demanded degrees means
/// that the box is too small.
const MAX_MASTER_RANK: usize = 2;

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
    /// Cut lines: integrals without one of them are dropped. A sweep with a
    /// cut has no certificate (the integrand identity needs every term).
    pub cut: Vec<usize>,
    /// Threads: sectors of one level in parallel; 0 uses the caller's pool.
    pub workers: usize,
    /// Zero sectors, fields and structures shared with other sweeps of the
    /// family; `None` keeps none.
    pub cache: Option<Arc<SweepCache>>,
    /// Structures are kept under names with this prefix: sweeps of very
    /// different degrees have their own.
    pub class: String,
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
    /// Random relations per right-hand side and sector.
    pub rows: usize,
    /// Largest numerator degree of the seeds.
    pub seed_degree: usize,
    /// Rows in every sector of the lattice, also without a demand: the box of
    /// a sector then holds the rows as well as the demand. Otherwise only in
    /// sectors with a demand, and only rows that its degree and its powers
    /// hold.
    pub everywhere: bool,
    /// With `everywhere`: the largest powers of the seeds' lines.
    pub dots: Vec<(usize, usize)>,
}

impl Default for NullRows {
    fn default() -> Self {
        Self {
            count: 0,
            rows: 4,
            seed_degree: 1,
            everywhere: false,
            dots: Vec::new(),
        }
    }
}

/// A fault that a test puts into a sweep; the telescoped check must see it.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SweepFault {
    /// One pushed integral is lost.
    LostPush,
    /// One pushed integral is added twice.
    DoubledPush,
    /// One pushed coefficient is wrong by one.
    ChangedPush,
}

impl Default for SweepOptions {
    fn default() -> Self {
        Self {
            top: Vec::new(),
            min_lines: 1,
            rules: BoxRules::measured(),
            cut: Vec::new(),
            workers: 1,
            cache: None,
            class: String::new(),
            learn: true,
            checkpoints: None,
            certificate: Some(CertificateOptions::default()),
            replay_relations: 4_000,
            seed: 7,
            nulls: NullRows::default(),
            fault: None,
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
    /// Whether a free integral of a degree that counts as too high for a local
    /// master is left within the demanded degrees, after all enlargements.
    pub open: bool,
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
fn family_fingerprint(family: &IntegralFamily, point: &SweepPoint) -> Result<u64, SolverError> {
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
    sectors: Vec<SectorReport>,
    dropped: u64,
}

/// Pending demand: per sector, per right-hand side, the flat array of the
/// sector's layout.
type Pending = HashMap<u64, Vec<Vec<Fe>>>;

const SHARDS: usize = 64;

/// Reduce the right-hand sides to terminals.
pub fn sweep(
    family: &IntegralFamily,
    point: &SweepPoint,
    demands: &[Demand],
    options: &SweepOptions,
) -> Result<SweepResult, SolverError> {
    let started = Instant::now();
    let input = |message: String| SolverError::InvalidInput(message);
    let slots = family.denominator_count();
    let everywhere = options.nulls.everywhere && options.nulls.count > 0;
    if demands.is_empty() && !everywhere {
        return Err(input("a sweep needs a demand".into()));
    }
    if !options.cut.is_empty() && options.certificate.is_some() {
        return Err(input(
            "a sweep with a cut has no certificate: the integrand identity needs every term".into(),
        ));
    }
    if let Some(dir) = &options.checkpoints {
        std::fs::create_dir_all(dir).map_err(|e| input(format!("checkpoint directory: {e}")))?;
    }
    let mut top_mask = 0u64;
    for &line in &options.top {
        if line >= slots || top_mask >> line & 1 == 1 {
            return Err(input("the top lines are not distinct slots".into()));
        }
        top_mask |= 1 << line;
    }
    let mut cut_mask = 0u64;
    for &line in &options.cut {
        if line >= slots || top_mask >> line & 1 == 0 {
            return Err(input("a cut line is not a line of the top sector".into()));
        }
        cut_mask |= 1 << line;
    }
    let cache = match &options.cache {
        Some(cache) => cache.clone(),
        None => Arc::new(SweepCache::new(family, SweepCacheOptions::default())?),
    };
    // Sectors whose integrals are zero: scaleless, or without a cut line.
    let vanishes = |mask: u64| -> Result<bool, SolverError> {
        Ok(mask & cut_mask != cut_mask || cache.is_zero(mask)?)
    };
    let rhs = demands.len() + options.nulls.count;
    let family_key = match &options.checkpoints {
        Some(_) => family_fingerprint(family, point)?,
        None => 0,
    };
    let prime = point.prime();
    let request = (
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
    // The largest powers of the sweep.
    let mut largest = vec![1i16; slots];
    for (integral, _) in demands.iter().flatten() {
        if integral.len() != slots {
            return Err(input(format!(
                "a demand integral has {} powers, not {slots}",
                integral.len()
            )));
        }
        for (entry, &power) in largest.iter_mut().zip(integral) {
            *entry = (*entry).max(power);
        }
    }
    if everywhere {
        for &(line, power) in &options.nulls.dots {
            let entry = largest
                .get_mut(line)
                .ok_or_else(|| input("a dotted line of the null rows is no slot".into()))?;
            *entry = (*entry).max(power as i16);
        }
    }
    // The boxes of a sector reach further than its demand, so its relations may
    // hand down larger powers.
    let top_lines = top_mask.count_ones() as usize;
    let mut margins = vec![0i16; top_lines + 1];
    for lines in (0..top_lines).rev() {
        margins[lines] = margins[lines + 1] + options.rules.dot_margin(lines + 1) as i16;
    }
    let shape = cache.shape(slots, &largest, &margins)?;
    // Distribute the demand over its sectors.
    let mut pending: Pending = HashMap::new();
    let mut dropped = 0u64;
    let mut terminals: Vec<Terminals> = vec![Terminals::new(); rhs];
    let mut reports: Vec<SectorReport> = Vec::new();
    let mut start = top_mask.count_ones() as usize;
    let base = demands.len();
    let context = options
        .certificate
        .as_ref()
        .map(|certificate| CertificateContext::new(family, point, certificate))
        .transpose()?;
    let checks = context.as_ref().map_or(0, CertificateContext::points);
    let zero = point.arith().zero();
    // Per right-hand side (the nulls excluded) and point of the certificate.
    let mut divergence_sum = vec![vec![zero; checks]; base];
    let mut dropped_sum = vec![vec![zero; checks]; base];
    let resumed = match &options.checkpoints {
        Some(dir) => read_checkpoint(
            dir,
            &CheckpointKey {
                prime,
                request: &request,
                family: family_key,
                top: top_mask,
                cut: cut_mask,
                options,
            },
        )?,
        None => None,
    };
    if let Some(checkpoint) = resumed {
        start = checkpoint.next_lines as usize;
        dropped = checkpoint.dropped;
        if checks > 0 {
            for (index, (d, e)) in checkpoint
                .divergence
                .iter()
                .zip(&checkpoint.dropped_sum)
                .enumerate()
            {
                for (slot, value) in d.iter().enumerate().take(checks) {
                    divergence_sum[index][slot] = point.arith().from_u64(*value);
                }
                for (slot, value) in e.iter().enumerate().take(checks) {
                    dropped_sum[index][slot] = point.arith().from_u64(*value);
                }
            }
        }
        reports = checkpoint.sectors;
        for (index, list) in checkpoint.terminals.into_iter().enumerate() {
            terminals[index] = list.into_iter().collect();
        }
        for (mask, index, integral, value) in checkpoint.pending {
            place(
                point,
                &shape,
                pending.entry(mask).or_insert_with(|| vec![Vec::new(); rhs]),
                mask,
                index as usize,
                &integral,
                value,
            )?;
        }
    } else {
        for (index, demand) in demands.iter().enumerate() {
            for (integral, coefficient) in demand {
                match sector_mask(integral, top_mask)? {
                    Some(mask) if vanishes(mask)? => {
                        dropped += 1;
                        if let Some(context) = &context {
                            add_integrand(
                                point,
                                context,
                                &mut dropped_sum[index],
                                integral,
                                *coefficient,
                            )?;
                        }
                    }
                    Some(mask) => place(
                        point,
                        &shape,
                        pending.entry(mask).or_insert_with(|| vec![Vec::new(); rhs]),
                        mask,
                        index,
                        integral,
                        *coefficient % prime,
                    )?,
                    None => return Err(input("a demand integral has no line".into())),
                }
            }
        }
    }
    let pool = match options.workers {
        0 => None,
        workers => Some(
            rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .map_err(|error| input(format!("thread pool: {error}")))?,
        ),
    };
    // With null rows everywhere: every sector of the lattice.
    let lattice = if everywhere {
        sectors(options, &cache)?
    } else {
        Vec::new()
    };
    let cpu = AtomicU64::new(0);
    let dropped_count = AtomicUsize::new(0);
    for lines in (options.min_lines..=start).rev() {
        let mut masks: Vec<u64> = pending
            .keys()
            .chain(&lattice)
            .copied()
            .filter(|mask| mask.count_ones() as usize == lines)
            .collect();
        if masks.is_empty() {
            continue;
        }
        masks.sort_unstable();
        masks.dedup();
        let work: Vec<(u64, Vec<Vec<Fe>>)> = masks
            .iter()
            .map(|mask| {
                let mut demand = pending.remove(mask).unwrap_or_default();
                demand.resize(rhs, Vec::new());
                (*mask, demand)
            })
            .collect();
        let shards: Vec<Mutex<Pending>> = (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect();
        let out: Mutex<Vec<(Vec<Terminals>, SectorReport)>> = Mutex::new(Vec::new());
        let level_divergence = Mutex::new(vec![vec![zero; checks]; base]);
        let level_dropped = Mutex::new(vec![vec![zero; checks]; base]);
        let level = || {
            work.par_iter()
                .try_for_each(|(mask, demand)| -> Result<(), SolverError> {
                    let mut sector = process(
                        family,
                        point,
                        options,
                        &cache,
                        &shape,
                        &vanishes,
                        context.as_ref(),
                        *mask,
                        demand,
                        base,
                    )?;
                    let mut own_divergence = vec![vec![zero; checks]; base];
                    for (index, totals) in sector.divergence.iter().enumerate().take(base) {
                        for (slot, value) in totals.iter().enumerate() {
                            own_divergence[index][slot] = *value;
                        }
                    }
                    let mut own_dropped = vec![vec![zero; checks]; base];
                    let shard = |child: u64| {
                        shards[(child as usize).wrapping_mul(0x9E37_79B9) % SHARDS]
                            .lock()
                            .expect("push shard")
                    };
                    for (index, integral, value) in &sector.extra {
                        let Some(child) = sector_mask(integral, top_mask)? else {
                            return Err(internal("a relation has an integral without lines"));
                        };
                        if vanishes(child)? {
                            continue;
                        }
                        place(
                            point,
                            &shape,
                            shard(child)
                                .entry(child)
                                .or_insert_with(|| vec![Vec::new(); rhs]),
                            child,
                            *index,
                            integral,
                            *value,
                        )?;
                    }
                    if let Some(fault) = options.fault {
                        put_fault(point, fault, &mut sector.reductions);
                    }
                    for (index, reduction) in sector.reductions.iter_mut().enumerate() {
                        for (layout, array) in std::mem::take(&mut reduction.children) {
                            let child = layout.mask;
                            if vanishes(child)? {
                                let mut failed = None;
                                let mut count = 0;
                                layout.visit(point.arith(), &array, |powers, value| {
                                    count += 1;
                                    if index < base
                                        && let Some(context) = &context
                                    {
                                        let integral: Vec<i16> =
                                            powers[..slots].iter().map(|&p| i16::from(p)).collect();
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
                                dropped_count.fetch_add(count, Ordering::Relaxed);
                                continue;
                            }
                            let mut map = shard(child);
                            let target = map.entry(child).or_insert_with(|| vec![Vec::new(); rhs]);
                            if target[index].is_empty() {
                                target[index] = array;
                            } else {
                                add_array(point.arith(), &mut target[index], &array);
                            }
                        }
                    }
                    cpu.fetch_add((sector.processor * 1e3) as u64, Ordering::Relaxed);
                    add_sums(point, &level_divergence, &own_divergence);
                    add_sums(point, &level_dropped, &own_dropped);
                    let mut own = vec![Terminals::new(); rhs];
                    for (index, reduction) in sector.reductions.iter_mut().enumerate() {
                        own[index] = std::mem::take(&mut reduction.masters).into_iter().collect();
                    }
                    out.lock().expect("output").push((own, sector.report));
                    Ok(())
                })
        };
        match &pool {
            Some(pool) => pool.install(level)?,
            None => level()?,
        }
        for shard in shards {
            for (mask, arrays) in shard.into_inner().expect("push shard") {
                let target = pending.entry(mask).or_insert_with(|| vec![Vec::new(); rhs]);
                for (own, array) in target.iter_mut().zip(arrays) {
                    if own.is_empty() {
                        *own = array;
                    } else {
                        add_array(point.arith(), own, &array);
                    }
                }
            }
        }
        dropped += dropped_count.swap(0, Ordering::Relaxed) as u64;
        for (index, (d, e)) in level_divergence
            .into_inner()
            .expect("divergence")
            .into_iter()
            .zip(level_dropped.into_inner().expect("dropped"))
            .enumerate()
        {
            for slot in 0..checks {
                divergence_sum[index][slot] =
                    point.arith().add(divergence_sum[index][slot], d[slot]);
                dropped_sum[index][slot] = point.arith().add(dropped_sum[index][slot], e[slot]);
            }
        }
        let mut out = out.into_inner().expect("output");
        out.sort_by(|(_, a), (_, b)| a.lines.cmp(&b.lines));
        for (own, report) in out {
            for (index, map) in own.into_iter().enumerate() {
                for (integral, value) in map {
                    let entry = terminals[index].entry(integral).or_insert(0);
                    *entry = (*entry + value) % prime;
                }
            }
            reports.push(report);
        }
        for map in &mut terminals {
            map.retain(|_, value| *value != 0);
        }
        if std::env::var_os("RUSTRED_SWEEP_PROGRESS").is_some() {
            let count = reports.iter().filter(|r| r.lines.len() == lines).count();
            let slowest = reports
                .iter()
                .filter(|r| r.lines.len() == lines)
                .map(|r| r.solve_seconds)
                .fold(0.0, f64::max);
            eprintln!(
                "[sweep] {lines} lines: {count} sectors done, {:.0} s, slowest solve {slowest:.1} s, {} terminals, {dropped} dropped",
                started.elapsed().as_secs_f64(),
                terminals.first().map_or(0, BTreeMap::len)
            );
        }
        if let Some(dir) = &options.checkpoints {
            let mut list = Vec::new();
            for (&mask, arrays) in &pending {
                let layout = shape.layout(mask)?;
                for (index, array) in arrays.iter().enumerate() {
                    for (integral, value) in layout.list(&shape, point.arith(), array) {
                        list.push((mask, index as u32, integral, value));
                    }
                }
            }
            write_checkpoint(
                dir,
                &Checkpoint {
                    version: SWEEP_VERSION,
                    prime,
                    dimension: request.0,
                    family: family_key,
                    top: top_mask,
                    cut: cut_mask,
                    rules: options.rules.clone(),
                    nulls: options.nulls.clone(),
                    certificate: certificate_key(options),
                    request: request.1.clone(),
                    next_lines: (lines - 1) as u32,
                    pending: list,
                    terminals: terminals
                        .iter()
                        .map(|map| map.iter().map(|(k, v)| (k.clone(), *v)).collect())
                        .collect(),
                    sectors: reports.clone(),
                    dropped,
                    divergence: to_u64(point, &divergence_sum),
                    dropped_sum: to_u64(point, &dropped_sum),
                },
            )?;
        }
    }
    if let Some(mask) = pending.keys().next() {
        return Err(internal(&format!(
            "a sector with fewer than {} lines (bits {mask:#x}) is not swept",
            options.min_lines
        )));
    }
    let telescoped = match &context {
        None => false,
        Some(context) => {
            for (index, demand) in demands.iter().enumerate() {
                for slot in 0..checks {
                    let arith = point.arith();
                    let mut left = arith.zero();
                    for (integral, coefficient) in demand {
                        let value = context.integrand(point, slot, integral)?;
                        left = arith.add_mul(left, value, arith.from_u64(*coefficient));
                    }
                    for (integral, coefficient) in &terminals[index] {
                        let value = context.integrand(point, slot, integral)?;
                        left = arith.sub_mul(left, value, arith.from_u64(*coefficient));
                    }
                    left = arith.sub(left, dropped_sum[index][slot]);
                    left = arith.sub(left, divergence_sum[index][slot]);
                    if !arith.is_zero(left) {
                        return Err(SolverError::Certification(format!(
                            "the telescoped sum of right-hand side {index} does not vanish at random point {slot}: a push was lost, doubled or misrouted, or a terminal is wrong"
                        )));
                    }
                }
            }
            true
        }
    };
    Ok(SweepResult {
        terminals,
        sectors: reports,
        seconds: started.elapsed().as_secs_f64(),
        processor_seconds: cpu.load(Ordering::Relaxed) as f64 / 1e3,
        dropped: dropped as usize,
        telescoped,
    })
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

/// The fields of a sector: of the lowest degree that has any.
pub(super) fn fields_of(
    cache: &SweepCache,
    family: &IntegralFamily,
    point: &SweepPoint,
    lines: &[usize],
) -> Result<Arc<TangentFields>, SolverError> {
    for degree in 2..=3 {
        let fields = cache.fields(family, point, lines, degree)?;
        if fields.action_rank() > 0 {
            return Ok(fields);
        }
    }
    Err(SolverError::Certification(format!(
        "no tangent field of degree 2 or 3 for lines {lines:?}"
    )))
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

/// Add an integral to the pending arrays of its sector.
fn place(
    point: &SweepPoint,
    shape: &SweepShape,
    arrays: &mut [Vec<Fe>],
    mask: u64,
    index: usize,
    integral: &[i16],
    value: u64,
) -> Result<(), SolverError> {
    let arith = point.arith();
    let layout = shape.layout(mask)?;
    let position = layout.place(shape, integral).ok_or_else(|| {
        SolverError::InvalidInput(format!("the integral {integral:?} is out of range"))
    })?;
    let array = &mut arrays[index];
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
        };
    }
}

/// The sector of an integral (bits of the lines with positive power); `None`
/// for an integral without lines. A positive power outside the top lines is an
/// error.
fn sector_mask(integral: &[i16], top: u64) -> Result<Option<u64>, SolverError> {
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
    Ok((mask != 0).then_some(mask))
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
#[allow(clippy::too_many_arguments)]
fn process(
    family: &IntegralFamily,
    point: &SweepPoint,
    options: &SweepOptions,
    cache: &SweepCache,
    shape: &Arc<SweepShape>,
    vanishes: IsZero<'_>,
    context: Option<&CertificateContext>,
    mask: u64,
    demand: &[Vec<Fe>],
    base: usize,
) -> Result<SectorOutput, SolverError> {
    let started = Instant::now();
    let slots = family.denominator_count();
    let lines: Vec<usize> = (0..slots).filter(|slot| mask >> slot & 1 == 1).collect();
    let field_started = Instant::now();
    let fields = fields_of(cache, family, point, &lines)?;
    let field_seconds = field_started.elapsed().as_secs_f64();
    let degree = fields.degree();
    // Demanded degree and powers.
    let mut rank = 0usize;
    let mut maxima = vec![0i16; slots];
    let arith = point.arith();
    let layout = shape.layout(mask)?;
    for array in demand {
        for degree in 0..layout.degrees(array.len()) {
            for (state, powers) in layout.states.iter().enumerate() {
                let piece = &array[layout.piece(degree, state)];
                if piece.iter().all(|&value| arith.is_zero(value)) {
                    continue;
                }
                rank = rank.max(degree);
                for (&line, &power) in layout.dotted.iter().zip(powers) {
                    maxima[line] = maxima[line].max(i16::from(power));
                }
            }
        }
    }
    // Null rows: the largest degree of their seeds. They enlarge the box only
    // when they are wanted in every sector.
    let nulls = &options.nulls;
    let seeds = match (nulls.count, nulls.everywhere) {
        (0, _) => None,
        (_, true) => {
            rank = rank.max(nulls.seed_degree + degree);
            for &(line, power) in &nulls.dots {
                if mask >> line & 1 == 1 {
                    maxima[line] = maxima[line].max(power as i16);
                }
            }
            Some(nulls.seed_degree)
        }
        (_, false) => rank
            .checked_sub(degree)
            .map(|limit| limit.min(nulls.seed_degree)),
    };
    let dot_margin = options.rules.dot_margin(lines.len()) as i16;
    let dotted: Vec<(usize, usize)> = lines
        .iter()
        .filter(|&&line| maxima[line] > 1)
        .map(|&line| (line, (maxima[line] + dot_margin) as usize))
        .collect();
    let margin = options.rules.rank_margin(lines.len());
    let wanted = (rank + margin).max(degree);
    let boxed = |rank: usize| SectorBox::new(slots, &lines, &dotted, rank, None);
    // Without a certificate, terms in vanishing sectors are not even made.
    let table_started = Instant::now();
    let tables = cache.tables(
        TableKey {
            prime: point.prime(),
            mask,
            dotted: dotted.clone(),
            cut: options.cut.clone(),
            filtered: context.is_none(),
            bounds: shape.bounds(),
        },
        point,
        &fields,
        &boxed(degree)?,
        shape,
        vanishes,
    )?;
    let table_seconds = table_started.elapsed().as_secs_f64();
    let solve_started = Instant::now();
    let name = format!("{}{}", options.class, structure_name(mask, &dotted));
    let mut replayed = false;
    let mut enlarged = 0usize;
    let mut sector = None;
    let mut box_rank = 0;
    let mut open = false;
    let is_open = |sector: &LearnedSector| {
        sector
            .report()
            .free_by_level
            .keys()
            .any(|&(degree, _)| degree > MAX_MASTER_RANK && degree <= rank)
    };
    // A known structure is used when its box holds the demand with the margin
    // of the rules, as the box of a fresh run would. A box that is open at the
    // demanded degrees is used only when a fresh run would keep it as well:
    // after all enlargements.
    if let Some(structure) = cache.structure(&name)?
        && structure.rank as usize >= wanted
    {
        box_rank = structure.rank as usize;
        let replay = LearnedSector::replay_with(
            &structure,
            &tables.templates,
            &fields,
            point,
            &boxed(box_rank)?,
            &learn_options(options),
            options.replay_relations,
        )?;
        open = is_open(&replay);
        if !open || box_rank >= wanted + MAX_EXTRA_MARGIN {
            replayed = true;
            sector = Some(replay);
        }
    }
    if sector.is_none() {
        if !options.learn {
            return Err(SolverError::InvalidInput(format!(
                "no structure of degree {wanted} for {name}"
            )));
        }
        loop {
            let full = wanted + enlarged;
            if full > MAX_POWER {
                return Err(internal("a box beyond the largest degree"));
            }
            let learned = LearnedSector::learn_with(
                &tables.templates,
                &fields,
                point,
                &boxed(full)?,
                &learn_options(options),
            )?;
            open = is_open(&learned);
            if open && enlarged < MAX_EXTRA_MARGIN {
                enlarged += 1;
                continue;
            }
            box_rank = full;
            cache.keep_structure(&name, learned.structure())?;
            sector = Some(learned);
            break;
        }
    }
    let sector = sector.ok_or_else(|| internal("no local solve"))?;
    let solve_seconds = solve_started.elapsed().as_secs_f64();
    // Random relations of the sector for the null right-hand sides.
    let mut extra = Vec::new();
    let mut own: Vec<Cow<'_, [Fe]>> = demand
        .iter()
        .map(|array| Cow::Borrowed(&array[..]))
        .collect();
    if let Some(seed_degree) = seeds {
        let mut random = rand::rngs::StdRng::seed_from_u64(options.seed ^ mask.rotate_left(17));
        for (index, array) in own.iter_mut().enumerate().skip(base) {
            let mut sum: BTreeMap<Vec<i16>, Fe> = BTreeMap::new();
            for _ in 0..nulls.rows {
                let weight = arith.from_u64(random.random_range(1..point.prime()));
                for (integral, value) in sector.random_relation(&mut random, seed_degree, &maxima) {
                    let entry = sum.entry(integral).or_insert_with(|| arith.zero());
                    *entry = arith.add_mul(*entry, arith.from_u64(value), weight);
                }
            }
            let mut here = vec![array.to_mut().clone()];
            for (integral, value) in sum {
                if arith.is_zero(value) {
                    continue;
                }
                let value = arith.to_u64(value);
                if sector_mask(&integral, u64::MAX)? == Some(mask) {
                    place(point, shape, &mut here, mask, 0, &integral, value)?;
                } else {
                    extra.push((index, integral, value));
                }
            }
            *array = Cow::Owned(here.swap_remove(0));
        }
    }
    // Reductions, each certified.
    let mut reductions = Vec::with_capacity(demand.len());
    let reduce_started = Instant::now();
    let mut certificate_seconds = 0.0;
    let mut certified = 0;
    for array in &own {
        reductions.push(sector.reduce_flat(&layout, array, &tables.plan, context.is_some())?);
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
        for ((index, _, _), values) in lists.iter().zip(context.check(point, &fields, &pairs)?) {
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
        lines,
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
        open,
        front: sector.report().front,
        pinched_terms: reductions.iter().map(|r| r.pinched_terms).sum(),
        field_seconds,
        table_seconds,
        solve_seconds,
        block_seconds: sector.seconds().blocks,
        front_seconds: sector.seconds().fronts,
        check_seconds: sector.seconds().checks,
        reduce_seconds,
        adjoint_seconds: reductions.iter().map(|r| r.adjoint_seconds).sum(),
        push_seconds: reductions.iter().map(|r| r.push_seconds).sum(),
        certificate_seconds,
    };
    Ok(SectorOutput {
        reductions,
        divergence,
        extra,
        report,
        processor: started.elapsed().as_secs_f64(),
    })
}

/// Options of the local solve: the threads of the sweep's pool.
fn learn_options(options: &SweepOptions) -> LearnOptions {
    LearnOptions {
        workers: 0,
        seed: options.seed,
        ..LearnOptions::default()
    }
}

/// File name of a structure: the sector and its dotted lines.
fn structure_name(mask: u64, dotted: &[(usize, usize)]) -> String {
    let tail: String = dotted
        .iter()
        .map(|(line, power)| format!("_{line}x{power}"))
        .collect();
    format!("sector-{mask:x}{tail}.structure")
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
