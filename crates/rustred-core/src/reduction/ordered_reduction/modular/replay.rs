//! Numeric replay of a recorded trace at one batch of points modulo one prime.
use symbolica::domains::finite_field::Zp64;
use symbolica::domains::{Ring, RingOps};
use symbolica::utils::resources::{self, ResourceLimitError};

use super::field::{Fe, batch_invert, horner, reduce};
use super::simd::{Coefficient, Kernel};
use super::{OpTag, Trace};

pub(super) enum ReplayError {
    /// The prime divides a constant coefficient's denominator.
    BadPrime,
    /// A key erased as exactly zero has a nonzero value at a valid point.
    ZeroDecision,
    /// A resource checkpoint refused to continue (e.g. a cancelled request).
    Stopped(ResourceLimitError),
}

/// Field operations (trace operations times points of the batch) between two
/// resource checkpoints of a replay: well below a millisecond of work, of
/// which the checkpoint is a negligible share.
const CHECKPOINT_ELEMENTS: usize = 1 << 16;

/// memlow1: field elements of one chunk of denominators inverted together
/// in [`evaluate_table`] (512 KB, and as much for the prefix products of the
/// batch inversion; one field inversion per chunk).
const INVERT_CHUNK_ELEMENTS: usize = 1 << 16;

/// memlow1 (review fix 3): most reduced coefficients of one chunk (8 MB); a
/// chunk ends early when its rows reach it (at width 1 a chunk has 65,536
/// rows of up to ~80 coefficients each).
const REDUCED_CHUNK_ELEMENTS: usize = 1 << 20;

/// Trace operations of a batch of `width` points between two checkpoints.
pub(super) fn checkpoint_interval(width: usize) -> usize {
    (CHECKPOINT_ELEMENTS / width.max(1)).max(1)
}

pub(super) struct ReplayBatch {
    /// Terminal-major values: `values[t * points + j]`.
    pub values: Vec<Fe>,
    /// Columns where every coefficient was finite.
    pub good: Vec<bool>,
    pub cancel_checks: usize,
}

/// Coefficient values for one batch.
struct Table {
    constants: Vec<Fe>,
    /// Polynomial-major: `polynomials[c * points + j]`.
    polynomials: Vec<Fe>,
}

fn evaluate_table(
    trace: &Trace,
    field: &Zp64,
    points: &[Fe],
    good: &mut [bool],
) -> Result<(Table, TableSeconds), ReplayError> {
    let width = points.len();
    let mut numerators = Vec::with_capacity(trace.constants.len());
    let mut denominators = Vec::with_capacity(trace.constants.len());
    for (numerator, denominator) in &trace.constants {
        numerators.push(reduce(field, numerator));
        denominators.push(reduce(field, denominator));
    }
    let mut bad_prime = false;
    batch_invert(field, &mut denominators, |_| bad_prime = true);
    if bad_prime {
        return Err(ReplayError::BadPrime);
    }
    let constants = numerators
        .iter()
        .zip(&denominators)
        .map(|(n, d)| field.mul(n, d))
        .collect();
    let total = trace.polynomials.len();
    let mut values = vec![field.zero(); total * width];
    // memlow1: the denominators are inverted per chunk of rows (Montgomery's
    // trick inside a chunk, one field inversion per chunk) instead of over a
    // second table of the size of `values` (whose batch inversion added a
    // third one for its prefix products): every batch of a round evaluates
    // its table at the same time, so these two transients took twice the
    // table's memory per point in flight. Inverses in a field are unique:
    // the same values, the same bad points.
    let chunk_rows = (INVERT_CHUNK_ELEMENTS / width.max(1)).max(1);
    let mut inverses: Vec<Fe> = Vec::with_capacity(chunk_rows.min(total) * width);
    // The coefficients of a chunk reduced modulo the prime, numerator then
    // denominator of each row (`ends[r]`: where row r's numerator and
    // denominator end), so that the three stages of a chunk (reduce, Horner,
    // invert) are timed apart (`TableSeconds`, a few clock reads per chunk).
    let mut reduced: Vec<Fe> = Vec::new();
    let mut ends: Vec<(usize, usize)> = Vec::with_capacity(chunk_rows.min(total));
    let interval = checkpoint_interval(width);
    let mut seconds = TableSeconds::default();
    let mut start = 0;
    while start < total {
        let last = (start + chunk_rows).min(total);
        let began = std::time::Instant::now();
        reduced.clear();
        ends.clear();
        let mut end = start;
        while end < last && reduced.len() < REDUCED_CHUNK_ELEMENTS {
            if end % interval == 0 {
                resources::checkpoint().map_err(ReplayError::Stopped)?;
            }
            let numerator_end = trace.polynomials.reduce_append(end, field, &mut reduced);
            ends.push((numerator_end, reduced.len()));
            end += 1;
        }
        let reduced_at = std::time::Instant::now();
        inverses.clear();
        let mut from = 0;
        for (offset, &(numerator_end, denominator_end)) in ends.iter().enumerate() {
            let row = (start + offset) * width;
            let numerator = &reduced[from..numerator_end];
            let denominator = &reduced[numerator_end..denominator_end];
            for (j, x) in points.iter().enumerate() {
                values[row + j] = horner(field, numerator, *x);
            }
            inverses.extend(points.iter().map(|x| horner(field, denominator, *x)));
            from = denominator_end;
        }
        let evaluated_at = std::time::Instant::now();
        // A chunk starts on a row: its position modulo the width is the point.
        batch_invert(field, &mut inverses, |position| {
            good[position % width] = false
        });
        for (value, inverse) in values[start * width..end * width].iter_mut().zip(&inverses) {
            *value = field.mul(&*value, inverse);
        }
        let inverted_at = std::time::Instant::now();
        seconds.reduce += (reduced_at - began).as_secs_f64();
        seconds.horner += (evaluated_at - reduced_at).as_secs_f64();
        seconds.invert += (inverted_at - evaluated_at).as_secs_f64();
        seconds.coefficients += reduced.len();
        start = end;
    }
    Ok((
        Table {
            constants,
            polynomials: values,
        },
        seconds,
    ))
}

/// memlow1 (coordinator 2026-12-03): where the time of one batch's
/// coefficient table goes: reducing the dense coefficients of every
/// polynomial modulo the prime, the Horner evaluations at the batch's points,
/// and the chunked inversion of the denominators (with the products); and the
/// number of dense coefficients reduced.
#[derive(Default)]
struct TableSeconds {
    reduce: f64,
    horner: f64,
    invert: f64,
    coefficients: usize,
}

/// memlow3: bytes that one point of a replay batch holds: the frontier weights
/// and the terminal accumulators (`replay`) and the coefficient table
/// (`evaluate_table`). The denominators are inverted per chunk of
/// `INVERT_CHUNK_ELEMENTS` (memlow1), a per-batch constant, not a per-point
/// cost (before that chunking they were a second table of the size of the
/// first: + polynomials x 8 bytes per point). Keep it in step with the
/// allocations of the two functions: the replay's bound on the points in
/// flight (`ModularCommon::replay_memory_mb`) divides by it.
pub(super) fn point_bytes(trace: &Trace) -> usize {
    (trace.slots + trace.terminal_slots + trace.polynomials.len()) * std::mem::size_of::<Fe>()
}

/// sampled-replay: a progress line of a replay every
/// `RUSTRED_REPLAY_PROGRESS` ops (default 2^28; 0 = silent): position / total,
/// anonymous memory, elapsed seconds and the rate since the start.
pub(super) struct Progress {
    kind: String,
    total: usize,
    every: usize,
    next: usize,
    started: std::time::Instant,
}

impl Progress {
    pub(super) fn new(kind: String, total: usize) -> Self {
        static EVERY: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let every = *EVERY.get_or_init(|| {
            std::env::var("RUSTRED_REPLAY_PROGRESS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1 << 28)
        });
        Self {
            kind,
            total,
            every,
            next: every,
            started: std::time::Instant::now(),
        }
    }

    /// Called with the number of ops replayed so far (cheap unless due).
    #[inline]
    pub(super) fn at(&mut self, position: usize) {
        if self.every == 0 || position < self.next {
            return;
        }
        self.next = position + self.every;
        let seconds = self.started.elapsed().as_secs_f64();
        let anon_kb: u64 = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("RssAnon:"))
                    .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
            })
            .unwrap_or(0);
        eprintln!(
            "rustred replay: {} op {position} / {} ({:.1} %), anon {:.2} GiB, {seconds:.0} s, {:.2} us/op",
            self.kind,
            self.total,
            100.0 * position as f64 / self.total.max(1) as f64,
            anon_kb as f64 / 1048576.0,
            1e6 * seconds / position.max(1) as f64
        );
    }
}

/// Astra proposal 3: `RUSTRED_REPLAY_PRODUCT_CACHE` entries (0 = off).
fn product_cache_entries() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("RUSTRED_REPLAY_PRODUCT_CACHE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    })
}

/// Evaluate the trace at `points` (distinct, Montgomery form) modulo `field`.
pub(super) fn replay(
    trace: &Trace,
    field: &Zp64,
    points: &[Fe],
) -> Result<ReplayBatch, ReplayError> {
    let width = points.len();
    let mut good = vec![true; width];
    let started = std::time::Instant::now();
    let (table, table_seconds) = evaluate_table(trace, field, points, &mut good)?;
    let table_wall = started.elapsed().as_secs_f64();
    let zero = field.zero();
    let one = field.one();
    let mut weights = vec![zero; trace.slots * width];
    let mut terminals = vec![zero; trace.terminal_slots * width];
    let mut active = vec![zero; width];
    let unit = vec![one; width];
    let mut cancel_checks = 0;
    let interval = checkpoint_interval(width);
    let mut countdown = interval;
    let kernel = Kernel::new(field);
    let mut progress = Progress::new(format!("sampled ({width} points)"), trace.ops.len());
    // Astra proposal 3 (RUSTRED_REPLAY_PRODUCT_CACHE=<entries>, off by default):
    // the products 'popped weight x coefficient' of the current Pop, keyed by
    // the whole coefficient reference, reused for its later destinations;
    // cleared at every Pop. Same field products, same additions: bit-identical.
    let cache_entries = product_cache_entries();
    let mut cache_keys: Vec<u32> = Vec::with_capacity(cache_entries);
    let mut cache_values: Vec<Fe> = vec![zero; cache_entries * width];
    let mut cache_next = 0usize;
    let (mut cache_hits, mut cache_misses) = (0u64, 0u64);
    for (index, op) in trace.ops.iter().enumerate() {
        countdown -= 1;
        if countdown == 0 {
            countdown = interval;
            resources::checkpoint().map_err(ReplayError::Stopped)?;
            progress.at(index);
        }
        let tag = op.tag();
        let slot = op.slot();
        match tag {
            OpTag::Pop => {
                active.copy_from_slice(&weights[slot * width..(slot + 1) * width]);
                cache_keys.clear();
                cache_next = 0;
                continue;
            }
            OpTag::Cancel | OpTag::TermCancel => {
                let target = if tag == OpTag::Cancel {
                    &weights[slot * width..(slot + 1) * width]
                } else {
                    &terminals[slot * width..(slot + 1) * width]
                };
                cancel_checks += 1;
                if target
                    .iter()
                    .zip(&good)
                    .any(|(value, good)| *good && !field.is_zero(value))
                {
                    return Err(ReplayError::ZeroDecision);
                }
                continue;
            }
            _ => {}
        }
        let source: &[Fe] = if tag == OpTag::Init { &unit } else { &active };
        let destination = match tag {
            OpTag::Init | OpTag::New | OpTag::Add => &mut weights[slot * width..(slot + 1) * width],
            _ => &mut terminals[slot * width..(slot + 1) * width],
        };
        let assign = matches!(tag, OpTag::Init | OpTag::New | OpTag::TermNew);
        let reference = op.coefficient;
        let coefficient = if reference.is_constant() {
            Coefficient::Constant(table.constants[reference.index()])
        } else {
            let row = reference.index() * width;
            Coefficient::Row(&table.polynomials[row..row + width])
        };
        if cache_entries == 0 || matches!(tag, OpTag::Init) {
            kernel.apply(field, destination, source, coefficient, assign);
            continue;
        }
        let key = reference.0;
        let at = match cache_keys.iter().position(|&k| k == key) {
            Some(at) => {
                cache_hits += 1;
                at
            }
            None => {
                cache_misses += 1;
                let at = if cache_keys.len() < cache_entries {
                    cache_keys.push(key);
                    cache_keys.len() - 1
                } else {
                    let at = cache_next;
                    cache_keys[at] = key;
                    cache_next = (cache_next + 1) % cache_entries;
                    at
                };
                kernel.apply(
                    field,
                    &mut cache_values[at * width..(at + 1) * width],
                    source,
                    coefficient,
                    true,
                );
                at
            }
        };
        let product = &cache_values[at * width..(at + 1) * width];
        if assign {
            destination.copy_from_slice(product);
        } else {
            for (d, p) in destination.iter_mut().zip(product) {
                *d = field.add(&*d, p);
            }
        }
    }
    if cache_entries > 0 {
        eprintln!(
            "rustred replay: product cache {cache_entries} entries, width {width}: {cache_hits} hits, {cache_misses} misses ({:.1} %)",
            100.0 * cache_hits as f64 / (cache_hits + cache_misses).max(1) as f64
        );
    }
    // memlow1 (coordinator 2026-12-03): the coefficient table's share of the
    // batch (`RUSTRED_ORDERED_MODULAR_STATS` only).
    if super::statistics_requested() {
        super::report_line(&format!(
            "{{\"stage\":\"batch\",\"points\":{width},\"polynomials\":{},\"constants\":{},\"dense_coefficients\":{},\
             \"ops\":{},\"table_seconds\":{table_wall:.3},\"reduce_seconds\":{:.3},\"horner_seconds\":{:.3},\
             \"invert_seconds\":{:.3},\"pass_seconds\":{:.3}}}",
            trace.polynomials.len(),
            trace.constants.len(),
            table_seconds.coefficients,
            trace.ops.len(),
            table_seconds.reduce,
            table_seconds.horner,
            table_seconds.invert,
            started.elapsed().as_secs_f64() - table_wall,
        ));
    }
    Ok(ReplayBatch {
        values: terminals,
        good,
        cancel_checks,
    })
}

#[cfg(test)]
mod tests {
    use symbolica::domains::finite_field::FiniteFieldCore;
    use symbolica::prelude::Integer;

    use super::super::{CONSTANT_FLAG, CoefRef, Op};
    use super::*;
    use crate::reduction::stopping::{MESSAGE, Stopping};

    /// `ops` additions of the input weight (3) times the constant 2 to one
    /// terminal: long enough for several checkpoints inside the replay.
    fn long_trace(ops: usize) -> Trace {
        let constant = |index: u32| CoefRef(index | CONSTANT_FLAG);
        let mut list = vec![
            Op::new(OpTag::Init, 0, constant(0)),
            Op::new(OpTag::Pop, 0, constant(0)),
        ];
        list.extend((0..ops).map(|_| Op::new(OpTag::TermAdd, 0, constant(1))));
        Trace {
            ops: list.into(),
            constants: vec![
                (Integer::from(3u64), Integer::one()),
                (Integer::from(2u64), Integer::one()),
            ],
            polynomials: Vec::new().into(),
            slots: 1,
            terminal_slots: 1,
            phase_starts: vec![],
        }
    }

    /// memlow1: the coefficient table with its denominators inverted per
    /// chunk holds the direct quotients over several chunks, and a
    /// denominator vanishing in the last chunk marks exactly its point bad
    /// (its entry stays zero).
    #[test]
    fn the_chunked_inversion_gives_the_direct_quotients_and_the_bad_point() {
        use super::super::field::DenseRational;
        use symbolica::domains::Field;
        let field = Zp64::new(1_000_000_007);
        let width = 16;
        // three chunks; row k is (k + x) / (k + 1 - x)
        let rows = 2 * INVERT_CHUNK_ELEMENTS / width + 3;
        let polynomials = (0..rows as u64)
            .map(|k| DenseRational {
                numerator: vec![Integer::from(k), Integer::one()],
                denominator: vec![Integer::from(k + 1), Integer::from(-1i64)],
            })
            .collect::<Vec<_>>()
            .into();
        let trace = Trace {
            ops: Vec::new().into(),
            constants: vec![],
            polynomials,
            slots: 0,
            terminal_slots: 0,
            phase_starts: vec![],
        };
        // the last point is a pole of the last row only
        let mut xs: Vec<u64> = (0..width as u64 - 1).map(|j| 10_000_000 + j).collect();
        xs.push(rows as u64);
        let points: Vec<Fe> = xs.iter().map(|&x| field.to_element(x)).collect();
        let mut good = vec![true; width];
        let Ok((table, _)) = evaluate_table(&trace, &field, &points, &mut good) else {
            panic!("evaluation failed");
        };
        assert_eq!(good.iter().filter(|good| !**good).count(), 1);
        assert!(!good[width - 1]);
        for k in 0..rows {
            for (j, &x) in xs.iter().enumerate() {
                let numerator = field.to_element(k as u64 + x);
                let denominator = field.sub(&field.to_element(k as u64 + 1), &field.to_element(x));
                let expected = if field.is_zero(&denominator) {
                    field.zero()
                } else {
                    field.mul(&numerator, &field.inv(&denominator))
                };
                assert_eq!(
                    table.polynomials[k * width + j],
                    expected,
                    "row {k} point {j}"
                );
            }
        }
    }

    /// A refused checkpoint inside the operation loop stops the replay with
    /// the refusal; an unrefused replay is unchanged.
    #[test]
    fn a_replay_stops_at_a_refused_checkpoint_inside_its_operations() {
        let width = 16;
        let ops = 5 * checkpoint_interval(width) + 7;
        let trace = long_trace(ops);
        let field = Zp64::new(1_000_000_007);
        let points: Vec<Fe> = (2..2 + width as u64).map(|x| field.to_element(x)).collect();
        let clean = Stopping::armed(None);
        let Ok(batch) = clean.run(|| replay(&trace, &field, &points)) else {
            panic!("clean replay failed");
        };
        let expected = field.to_element(6 * ops as u64);
        assert!(batch.values.iter().all(|value| *value == expected));
        let checkpoints = clean.seen();
        // Every interval of operations, none in the empty coefficient table.
        assert_eq!(checkpoints, (ops + 2) / checkpoint_interval(width));
        for stop_at in 1..=checkpoints {
            let stopping = Stopping::armed(Some(stop_at));
            match stopping.run(|| replay(&trace, &field, &points)) {
                Err(ReplayError::Stopped(ResourceLimitError::MonitorUnavailable {
                    message,
                    ..
                })) => assert_eq!(message, MESSAGE),
                _ => panic!("checkpoint {stop_at} did not stop the replay"),
            }
            assert_eq!(stopping.seen(), stop_at);
        }
    }
}
