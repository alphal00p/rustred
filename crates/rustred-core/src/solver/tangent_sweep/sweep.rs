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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use rand::{Rng, SeedableRng};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::family::IntegralFamily;

use super::super::SolverError;
use super::super::sector_box::IdentityRouter;
use super::boxes::{BoxRules, MAX_POWER, SectorBox};
use super::certificate::{CertificateContext, CertificateOptions};
use super::fields::TangentFields;
use super::local::{LearnOptions, LearnedSector, SectorReduction, WeightedIntegral};
use super::point::{Fe, SweepPoint};
use super::structure::SectorStructure;

/// Version of the sweep's files (checkpoints, structure names).
pub const SWEEP_VERSION: u32 = 2;

/// Largest degree of the numerator of a free column that counts as a local
/// master; a free column of a higher degree within the demanded degrees means
/// that the box is too small.
const MAX_MASTER_RANK: usize = 2;

/// Enlargements of a box that stays open.
const MAX_EXTRA_MARGIN: usize = 3;

/// Options of [`sweep`].
pub struct SweepOptions {
    /// Lines of the top sector.
    pub top: Vec<usize>,
    /// Fewest lines that are swept (a pushed integral of a sector with fewer
    /// lines is an error unless it is scaleless).
    pub min_lines: usize,
    pub rules: BoxRules,
    /// Threads: sectors of one level in parallel.
    pub workers: usize,
    /// Structures are read from and written to this directory.
    pub structures: Option<PathBuf>,
    /// The state after every level is written here and the sweep resumes from
    /// the last complete one.
    pub checkpoints: Option<PathBuf>,
    /// Certificate of every reduction; `None` switches it off.
    pub certificate: Option<CertificateOptions>,
    /// Random relations that a replay tests.
    pub replay_relations: usize,
    /// Random numbers of the learns and of the injected rows.
    pub seed: u64,
    /// Further right-hand sides that are zero: at every sector a random
    /// relation of it, with all its terms. Their terminals are the relations
    /// among the terminals ([`SweepResult::eliminate`]).
    pub nulls: usize,
    /// Test hook: a fault that the telescoped check must see.
    #[doc(hidden)]
    pub fault: Option<SweepFault>,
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
            workers: 1,
            structures: None,
            checkpoints: None,
            certificate: Some(CertificateOptions::default()),
            replay_relations: 4_000,
            seed: 7,
            nulls: 0,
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
    pub field_seconds: f64,
    pub solve_seconds: f64,
    pub reduce_seconds: f64,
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
    /// The family at this point, the top sector and the box rules: the
    /// integrand of the certificate does not depend on them, so no other check
    /// sees a checkpoint of another family.
    family: u64,
    top: u64,
    rules: BoxRules,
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

/// Sparse pending demand: per sector, per right-hand side.
type Pending = HashMap<u64, Vec<HashMap<Vec<i16>, u64>>>;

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
    if options.workers == 0 || demands.is_empty() {
        return Err(input(
            "a sweep needs a positive number of workers and a demand".into(),
        ));
    }
    if let Some(dir) = &options.structures {
        std::fs::create_dir_all(dir).map_err(|e| input(format!("structure directory: {e}")))?;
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
    let router = IdentityRouter::new(family)?;
    let family_key = family_fingerprint(family, point)?;
    let rhs = demands.len() + options.nulls;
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
                rules: &options.rules,
                certificate: certificate_key(options),
                rhs,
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
            let maps = pending
                .entry(mask)
                .or_insert_with(|| vec![HashMap::new(); rhs]);
            maps[index as usize].insert(integral, value);
        }
    } else {
        for (index, demand) in demands.iter().enumerate() {
            for (integral, coefficient) in demand {
                if integral.len() != slots {
                    return Err(input(format!(
                        "a demand integral has {} powers, not {slots}",
                        integral.len()
                    )));
                }
                match sector_mask(integral, top_mask)? {
                    Some(mask) if router.is_zero_bits(mask)? => {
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
                    Some(mask) => add(
                        pending
                            .entry(mask)
                            .or_insert_with(|| vec![HashMap::new(); rhs]),
                        index,
                        integral,
                        *coefficient % prime,
                        prime,
                    ),
                    None => return Err(input("a demand integral has no line".into())),
                }
            }
        }
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(options.workers)
        .build()
        .map_err(|error| input(format!("thread pool: {error}")))?;
    let cpu = AtomicU64::new(0);
    let dropped_count = AtomicUsize::new(0);
    for lines in (options.min_lines..=start).rev() {
        let mut masks: Vec<u64> = pending
            .keys()
            .copied()
            .filter(|mask| mask.count_ones() as usize == lines)
            .collect();
        if masks.is_empty() {
            continue;
        }
        masks.sort_unstable();
        let work: Vec<(u64, Vec<Demand>)> = masks
            .iter()
            .map(|mask| {
                let maps = pending.remove(mask).unwrap_or_default();
                let demand = maps
                    .into_iter()
                    .map(|map| map.into_iter().filter(|(_, v)| *v != 0).collect())
                    .collect();
                (*mask, demand)
            })
            .collect();
        let shards: Vec<Mutex<Pending>> = (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect();
        let out: Mutex<Vec<(Vec<Terminals>, SectorReport)>> = Mutex::new(Vec::new());
        let level_divergence = Mutex::new(vec![vec![zero; checks]; base]);
        let level_dropped = Mutex::new(vec![vec![zero; checks]; base]);
        pool.install(|| {
            work.par_iter()
                .try_for_each(|(mask, demand)| -> Result<(), SolverError> {
                    let sector = process(
                        family,
                        point,
                        options,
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
                    for (index, integral, value) in &sector.extra {
                        let Some(child) = sector_mask(integral, top_mask)? else {
                            return Err(internal("a relation has an integral without lines"));
                        };
                        if router.is_zero_bits(child)? {
                            continue;
                        }
                        let shard = &shards[(child as usize).wrapping_mul(0x9E37_79B9) % SHARDS];
                        let mut map = shard.lock().expect("push shard");
                        add(
                            map.entry(child)
                                .or_insert_with(|| vec![HashMap::new(); rhs]),
                            *index,
                            integral,
                            *value,
                            prime,
                        );
                    }
                    let mut faults = 0usize;
                    for (index, reduction) in sector.reductions.iter().enumerate() {
                        for (integral, coefficient) in &reduction.pushes {
                            faults += 1;
                            let Some(child) = sector_mask(integral, top_mask)? else {
                                return Err(internal("a pushed integral has no line"));
                            };
                            let fault = options.fault.filter(|_| faults == 7);
                            if fault == Some(SweepFault::LostPush) {
                                continue;
                            }
                            let coefficient = &match fault {
                                Some(SweepFault::ChangedPush) => (*coefficient + 1) % prime,
                                _ => *coefficient,
                            };
                            if router.is_zero_bits(child)? {
                                dropped_count.fetch_add(1, Ordering::Relaxed);
                                if index < base
                                    && let Some(context) = &context
                                {
                                    add_integrand(
                                        point,
                                        context,
                                        &mut own_dropped[index],
                                        integral,
                                        *coefficient,
                                    )?;
                                }
                                continue;
                            }
                            let shard =
                                &shards[(child as usize).wrapping_mul(0x9E37_79B9) % SHARDS];
                            let mut map = shard.lock().expect("push shard");
                            let maps = map
                                .entry(child)
                                .or_insert_with(|| vec![HashMap::new(); rhs]);
                            add(maps, index, integral, *coefficient, prime);
                            if fault == Some(SweepFault::DoubledPush) {
                                add(maps, index, integral, *coefficient, prime);
                            }
                        }
                    }
                    cpu.fetch_add((sector.processor * 1e3) as u64, Ordering::Relaxed);
                    add_sums(point, &level_divergence, &own_divergence);
                    add_sums(point, &level_dropped, &own_dropped);
                    let mut own = vec![Terminals::new(); rhs];
                    for (index, reduction) in sector.reductions.iter().enumerate() {
                        own[index] = reduction.masters.iter().cloned().collect();
                    }
                    out.lock().expect("output").push((own, sector.report));
                    Ok(())
                })
        })?;
        for shard in shards {
            for (mask, maps) in shard.into_inner().expect("push shard") {
                let target = pending
                    .entry(mask)
                    .or_insert_with(|| vec![HashMap::new(); rhs]);
                for (index, map) in maps.into_iter().enumerate() {
                    for (integral, value) in map {
                        add_value(&mut target[index], integral, value, prime);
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
        for (own, report) in out.into_inner().expect("output") {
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
                terminals[0].len()
            );
        }
        if let Some(dir) = &options.checkpoints {
            write_checkpoint(
                dir,
                &Checkpoint {
                    version: SWEEP_VERSION,
                    prime,
                    dimension: request.0,
                    family: family_key,
                    top: top_mask,
                    rules: options.rules.clone(),
                    certificate: certificate_key(options),
                    request: request.1.clone(),
                    next_lines: (lines - 1) as u32,
                    pending: pending
                        .iter()
                        .flat_map(|(mask, maps)| {
                            maps.iter().enumerate().flat_map(move |(index, map)| {
                                map.iter().map(move |(integral, value)| {
                                    (*mask, index as u32, integral.clone(), *value)
                                })
                            })
                        })
                        .collect(),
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

/// Sum `value` into a map, dropping the entry when it becomes zero.
fn add_value(map: &mut HashMap<Vec<i16>, u64>, integral: Vec<i16>, value: u64, prime: u64) {
    match map.entry(integral) {
        std::collections::hash_map::Entry::Occupied(mut entry) => {
            let sum = (u128::from(*entry.get()) + u128::from(value)) % u128::from(prime);
            if sum == 0 {
                entry.remove();
            } else {
                *entry.get_mut() = sum as u64;
            }
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
            if value != 0 {
                entry.insert(value);
            }
        }
    }
}

fn add(
    maps: &mut [HashMap<Vec<i16>, u64>],
    index: usize,
    integral: &[i16],
    value: u64,
    prime: u64,
) {
    add_value(&mut maps[index], integral.to_vec(), value, prime);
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
    reductions: Vec<SectorReduction>,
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
    family: &IntegralFamily,
    point: &SweepPoint,
    options: &SweepOptions,
    context: Option<&CertificateContext>,
    mask: u64,
    demand: &[Demand],
    base: usize,
) -> Result<SectorOutput, SolverError> {
    let started = Instant::now();
    let slots = family.denominator_count();
    let lines: Vec<usize> = (0..slots).filter(|slot| mask >> slot & 1 == 1).collect();
    // Demanded degree and powers.
    let mut rank = 0usize;
    let mut maxima = vec![0i16; slots];
    for list in demand {
        for (powers, _) in list {
            let degree: i32 = powers
                .iter()
                .enumerate()
                .filter(|(slot, _)| mask >> slot & 1 == 0)
                .map(|(_, &power)| i32::from(-power))
                .sum();
            rank = rank.max(usize::try_from(degree).map_err(|_| internal("a positive power"))?);
            for &line in &lines {
                maxima[line] = maxima[line].max(powers[line]);
            }
        }
    }
    let dot_margin = options.rules.dot_margin(lines.len()) as i16;
    let dotted: Vec<(usize, usize)> = lines
        .iter()
        .filter(|&&line| maxima[line] > 1)
        .map(|&line| (line, (maxima[line] + dot_margin) as usize))
        .collect();
    // Fields of the lowest degree that has any.
    let field_started = Instant::now();
    let mut fields = None;
    for degree in 2..=3 {
        let candidate = TangentFields::generate_here(family, point, &lines, degree)?;
        if candidate.action_rank() > 0 {
            fields = Some(candidate);
            break;
        }
    }
    let fields = fields.ok_or_else(|| {
        SolverError::Certification(format!(
            "no tangent field of degree 2 or 3 for lines {lines:?}"
        ))
    })?;
    let field_seconds = field_started.elapsed().as_secs_f64();
    let margin = options.rules.rank_margin(lines.len());
    let solve_started = Instant::now();
    let structure_file = options
        .structures
        .as_ref()
        .map(|dir| dir.join(structure_name(mask, &dotted)));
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
    let wanted = (rank + margin).max(fields.degree());
    if let Some(path) = &structure_file
        && let Some(structure) = read_structure(path)?
        && structure.rank as usize >= wanted
        && structure.dotted.len() == dotted.len()
    {
        let stored: Vec<(usize, usize)> = structure
            .dotted
            .iter()
            .map(|&(line, power)| (line as usize, power as usize))
            .collect();
        if stored == dotted {
            let rank = structure.rank as usize;
            let bx = SectorBox::new(slots, &lines, &dotted, rank, None)?;
            let replay = LearnedSector::replay(
                &structure,
                &fields,
                point,
                &bx,
                &[],
                &learn_options(options, 0),
                options.replay_relations,
            )?;
            open = is_open(&replay);
            if !open || rank >= wanted + MAX_EXTRA_MARGIN {
                replayed = true;
                box_rank = rank;
                sector = Some(replay);
            }
        }
    }
    if sector.is_none() {
        let mut extra = 0;
        loop {
            let full = wanted + extra;
            if full > MAX_POWER {
                return Err(internal("a box beyond the largest degree"));
            }
            let bx = SectorBox::new(slots, &lines, &dotted, full, None)?;
            let learned =
                LearnedSector::learn(&fields, point, &bx, &[], &learn_options(options, 0))?;
            open = is_open(&learned);
            if open && extra < MAX_EXTRA_MARGIN {
                extra += 1;
                enlarged += 1;
                continue;
            }
            box_rank = full;
            if let Some(path) = &structure_file {
                write_atomic(path, &learned.structure().to_bytes()?)?;
            }
            sector = Some(learned);
            break;
        }
    }
    let sector = sector.ok_or_else(|| internal("no local solve"))?;
    let solve_seconds = solve_started.elapsed().as_secs_f64();
    // A random relation of the sector for every null right-hand side.
    let mut extra = Vec::new();
    let mut own: Vec<Demand> = demand.to_vec();
    let mut random = rand::rngs::StdRng::seed_from_u64(options.seed ^ mask.rotate_left(17));
    for (index, list) in own.iter_mut().enumerate().skip(base) {
        let field = random.random_range(0..fields.action_rank() as u32);
        let seed = random.random::<u64>() >> 8;
        for (integral, value) in sector.relation_demand(field, seed) {
            if sector_mask(&integral, u64::MAX)? == Some(mask) {
                list.push((integral, value));
            } else {
                extra.push((index, integral, value));
            }
        }
    }
    // Reductions, each certified.
    let mut reductions = Vec::with_capacity(demand.len());
    let reduce_started = Instant::now();
    let mut certificate_seconds = 0.0;
    let mut certified = 0;
    let want = options.certificate.is_some();
    for list in &own {
        reductions.push(sector.reduce_with(list, want)?);
    }
    let mut divergence = vec![Vec::new(); own.len()];
    if let Some(context) = context {
        let check = Instant::now();
        let pairs: Vec<(&[WeightedIntegral], &SectorReduction)> = own
            .iter()
            .zip(&reductions)
            .filter(|(list, _)| !list.is_empty())
            .map(|(list, reduction)| (list.as_slice(), reduction))
            .collect();
        certified = pairs.len();
        let totals = context.check(point, &fields, &pairs)?;
        for ((index, list), values) in own
            .iter()
            .enumerate()
            .filter(|(_, l)| !l.is_empty())
            .zip(totals)
        {
            let _ = list;
            divergence[index] = values;
        }
        certificate_seconds = check.elapsed().as_secs_f64();
    }
    for reduction in &mut reductions {
        reduction.multipliers = Vec::new();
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
        pushed: reductions.iter().map(|r| r.pushes.len()).sum(),
        certified,
        enlarged,
        open,
        field_seconds,
        solve_seconds,
        reduce_seconds,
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
fn learn_options(options: &SweepOptions, workers: usize) -> LearnOptions {
    LearnOptions {
        workers,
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

fn read_structure(path: &Path) -> Result<Option<SectorStructure>, SolverError> {
    match std::fs::read(path) {
        Ok(bytes) => SectorStructure::from_bytes(&bytes).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(SolverError::InvalidInput(format!(
            "structure file {}: {error}",
            path.display()
        ))),
    }
}

/// Write bytes under a temporary name, then rename.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SolverError> {
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&temporary, bytes)
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|error| SolverError::InvalidInput(format!("{}: {error}", path.display())))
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
    rules: &'a BoxRules,
    certificate: (u64, u64),
    rhs: usize,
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
    if checkpoint.rules != *key.rules {
        return other("other box rules");
    }
    if checkpoint.request != key.request.1 {
        return other("another demand");
    }
    if checkpoint.terminals.len() != key.rhs {
        return other("another number of null right-hand sides");
    }
    if checkpoint.certificate != key.certificate {
        return Err(SolverError::InvalidInput(format!(
            "the checkpoint was written with {} certificate points (seed {}), this sweep has {} (seed {}): the sums of the telescoped check are at those points; resume with the same certificate or start again in another directory",
            checkpoint.certificate.0,
            checkpoint.certificate.1,
            key.certificate.0,
            key.certificate.1
        )));
    }
    Ok(Some(checkpoint))
}
