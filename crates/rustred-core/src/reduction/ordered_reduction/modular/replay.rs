//! Numeric replay of a recorded trace at one batch of points modulo one prime.
use crate::resources::{self, ResourceLimitError};
use symbolica::domains::finite_field::Zp64;
use symbolica::domains::{Ring, RingOps};

use super::field::{Fe, batch_invert, batch_invert_with, horner, reduce};
use super::simd::{Coefficient, Kernel};
use super::window::{CHUNK, Window};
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
/// (512 KB, and as much for the prefix products of the batch inversion; one
/// field inversion per chunk).
pub(super) const INVERT_CHUNK_ELEMENTS: usize = 1 << 16;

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

/// The values of the rational constants modulo `field`.
pub(super) fn evaluate_constants(trace: &Trace, field: &Zp64) -> Result<Vec<Fe>, ReplayError> {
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
    Ok(numerators
        .iter()
        .zip(&denominators)
        .map(|(n, d)| field.mul(n, d))
        .collect())
}

/// memlow2 (A): the windowed polynomial values of one batch
/// (`window.rs`): `values[row * width + j]`, rows filled chunk by chunk in
/// the window's evaluation order.
struct Polynomials<'t> {
    trace: &'t Trace,
    window: &'t Window,
    values: Vec<Fe>,
    /// Positions `0..evaluated` of the evaluation order are evaluated.
    evaluated: usize,
    /// The coefficients of the rows inverted together, reduced modulo the
    /// prime (at most `INVERT_CHUNK_ELEMENTS / width` rows, one at least, and
    /// at most a window chunk), and where each row's numerator and
    /// denominator end.
    reduced: Vec<Fe>,
    ends: Vec<(usize, usize)>,
    denominators: Vec<Fe>,
    prefix: Vec<Fe>,
    seconds: TableSeconds,
}

/// memlow1 (coordinator 2026-12-03): where the time of one batch's
/// coefficient evaluation goes: reducing the dense coefficients modulo the
/// prime, the Horner evaluations at the batch's points, and the chunked
/// inversion of the denominators (with the products); and the number of
/// dense coefficients reduced.
#[derive(Default)]
struct TableSeconds {
    reduce: f64,
    horner: f64,
    invert: f64,
    coefficients: usize,
}

/// memlow3: bytes that one point of a replay batch holds: the frontier weights
/// and the terminal accumulators (`replay`) and the coefficient table, which is
/// the window's rows (memlow2 (A), `Polynomials::new`), not one row per
/// polynomial. The denominators are inverted per group of at most a window
/// chunk of rows, a per-batch constant, not a per-point cost. Keep it in step
/// with the allocations of `replay` and `Polynomials::new`: the replay's bound
/// on the points in flight (`ModularCommon::replay_memory_mb`) divides by it.
/// Plans the window if it is not planned yet (the first replay would). With
/// `RUSTRED_REPLAY_PRODUCT_CACHE=<n>` (off by default) a batch also holds the
/// n cached products per point.
pub(super) fn point_bytes(trace: &Trace) -> usize {
    (trace.slots + trace.terminal_slots + trace.window().row_count() + product_cache_entries())
        * std::mem::size_of::<Fe>()
}

impl TableSeconds {
    fn total(&self) -> f64 {
        self.reduce + self.horner + self.invert
    }
}

impl<'t> Polynomials<'t> {
    fn new(trace: &'t Trace, field: &Zp64, width: usize) -> Self {
        let window = trace.window();
        assert_eq!(
            window.ops(),
            trace.ops.len(),
            "the coefficient window was planned for another trace"
        );
        Self {
            trace,
            window,
            values: filled(window.row_count() * width, field.zero()),
            evaluated: 0,
            reduced: Vec::new(),
            ends: Vec::new(),
            denominators: Vec::new(),
            prefix: Vec::new(),
            seconds: TableSeconds::default(),
        }
    }

    /// The row of `polynomial`, evaluating its chunk at its first use.
    #[inline]
    fn row(
        &mut self,
        polynomial: usize,
        field: &Zp64,
        points: &[Fe],
        good: &mut [bool],
    ) -> Result<&[Fe], ReplayError> {
        let width = points.len();
        let position = self.window.position(polynomial);
        if position >= self.evaluated {
            // Polynomials are evaluated in first-use order: the first use of
            // an unevaluated one is that of the next chunk's first member.
            assert_eq!(
                position, self.evaluated,
                "a polynomial is used before the window's evaluation order reaches it"
            );
            let end = (position + CHUNK).min(self.window.referenced());
            self.evaluate(position..end, field, points, good, true)?;
            self.evaluated = end;
        }
        let row = self.window.row(polynomial) * width;
        Ok(&self.values[row..row + width])
    }

    /// memlow3: prefetch the value row `polynomial` occupies in the window (a
    /// hint only: the row may not be evaluated yet, or still hold an earlier
    /// polynomial of the same row).
    #[inline(always)]
    fn prefetch(&self, polynomial: usize, width: usize) {
        let row = self.window.row(polynomial);
        if let Some(values) = self.values.get(row * width..(row + 1) * width) {
            prefetch_row(values);
        }
    }

    /// Evaluate the polynomials at `positions` of the evaluation order into
    /// their rows (`store`), or only mark the points where a denominator
    /// vanishes (`!store`: polynomials no op references). The coefficients
    /// are decoded only through the dense table (`reduce_append`); the
    /// denominators are inverted in groups of whole rows, so that an
    /// element's position modulo the width is its point.
    fn evaluate(
        &mut self,
        positions: std::ops::Range<usize>,
        field: &Zp64,
        points: &[Fe],
        good: &mut [bool],
        store: bool,
    ) -> Result<(), ReplayError> {
        resources::checkpoint().map_err(ReplayError::Stopped)?;
        let width = points.len();
        let rows = (INVERT_CHUNK_ELEMENTS / width.max(1)).max(1);
        let mut start = positions.start;
        while start < positions.end {
            let end = (start + rows).min(positions.end);
            let began = std::time::Instant::now();
            self.reduced.clear();
            self.ends.clear();
            for position in start..end {
                let polynomial = self.window.polynomial(position);
                let numerator_end =
                    self.trace
                        .polynomials
                        .reduce_append(polynomial, field, &mut self.reduced);
                self.ends.push((numerator_end, self.reduced.len()));
            }
            let reduced_at = std::time::Instant::now();
            self.denominators.clear();
            let mut from = 0;
            for (member, &(numerator_end, denominator_end)) in self.ends.iter().enumerate() {
                if store {
                    let row = self.window.row(self.window.polynomial(start + member)) * width;
                    let numerator = &self.reduced[from..numerator_end];
                    for (j, x) in points.iter().enumerate() {
                        self.values[row + j] = horner(field, numerator, *x);
                    }
                }
                let denominator = &self.reduced[numerator_end..denominator_end];
                self.denominators
                    .extend(points.iter().map(|x| horner(field, denominator, *x)));
                from = denominator_end;
            }
            let evaluated_at = std::time::Instant::now();
            batch_invert_with(
                field,
                &mut self.denominators,
                &mut self.prefix,
                |position| good[position % width] = false,
            );
            if store {
                for member in 0..end - start {
                    let row = self.window.row(self.window.polynomial(start + member)) * width;
                    let column = member * width;
                    for j in 0..width {
                        self.values[row + j] =
                            field.mul(&self.values[row + j], &self.denominators[column + j]);
                    }
                }
            }
            let inverted_at = std::time::Instant::now();
            self.seconds.reduce += (reduced_at - began).as_secs_f64();
            self.seconds.horner += (evaluated_at - reduced_at).as_secs_f64();
            self.seconds.invert += (inverted_at - evaluated_at).as_secs_f64();
            self.seconds.coefficients += self.reduced.len();
            start = end;
        }
        Ok(())
    }
}

/// `RUSTRED_REPLAY_PROGRESS` is not 0: progress lines are written.
pub(super) fn progress_enabled() -> bool {
    progress_every() != 0
}

fn progress_every() -> usize {
    static EVERY: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| {
        std::env::var("RUSTRED_REPLAY_PROGRESS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1 << 28)
    })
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
        let every = progress_every();
        Self {
            kind,
            total,
            every,
            next: every,
            started: std::time::Instant::now(),
        }
    }

    /// Seconds since the replay began.
    pub(super) fn seconds(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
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

/// memlow3: how many ops ahead the replay's pass prefetches the rows the op
/// will touch (its weight or terminal row and its coefficient's window row):
/// `RUSTRED_REPLAY_PREFETCH=<ops>`, 0 = off. A narrow batch's rows are one or
/// two cache lines scattered over a frontier far larger than the caches, so
/// each op otherwise waits for memory. Measured (memlow3, d5 / L6d1 at 16
/// threads, the two arms side by side): replay -12 % on an EPYC 9654, -3 to
/// -4 % on an EPYC 7742. A prefetch is only a hint: values and rows are
/// unchanged.
pub(super) fn prefetch_distance() -> usize {
    let forced = PREFETCH_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
    if forced != usize::MAX {
        return forced;
    }
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("RUSTRED_REPLAY_PREFETCH")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(PREFETCH_DEFAULT)
    })
}

/// The default prefetch distance (ops ahead).
const PREFETCH_DEFAULT: usize = 8;

/// replay-io-simd-u32 width bench: the prefetch distance of the next
/// batches (`usize::MAX`: the setting), alternated in one process.
pub(super) static PREFETCH_OVERRIDE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(usize::MAX);

/// replay-io-simd-u32 (coordinator 2026-12-13): `RUSTRED_REPLAY_HUGEPAGE=1`
/// (off by default) advises a batch's frontier weights and coefficient
/// window for transparent huge pages (`madvise(MADV_HUGEPAGE)` before their
/// pages are first touched): the replay touches their rows at random, and
/// 2 MiB pages cut the dTLB misses of a frontier of many GiB. It needs THP
/// allowed for the process: the host's mode `madvise` (or `always`), and
/// under mimalloc `MIMALLOC_ALLOW_THP=1` (`MIMALLOC_ALLOW_THP=0` disables
/// THP for the whole process with `prctl(PR_SET_THP_DISABLE)`, and the hint
/// is then ignored). A page-size hint: values unchanged.
pub(super) fn hugepage() -> bool {
    match HUGEPAGE_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("RUSTRED_REPLAY_HUGEPAGE").as_deref().map(str::trim),
            Ok("1" | "on" | "true")
        )
    })
}

/// The width bench's hugepage arm (0: the setting, 1: off, 2: on).
pub(super) static HUGEPAGE_OVERRIDE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0);

/// `n` copies of `value`; with [`hugepage`] the buffer is advised for huge
/// pages before its pages are first written.
pub(super) fn filled<E: Copy>(n: usize, value: E) -> Vec<E> {
    if !hugepage() {
        return vec![value; n];
    }
    let mut values = Vec::with_capacity(n);
    let bytes = n * std::mem::size_of::<E>();
    let page = 4096usize;
    let start = (values.as_ptr() as usize).div_ceil(page) * page;
    let end = (values.as_ptr() as usize + bytes) / page * page;
    if end > start {
        // SAFETY: the range lies inside the vector's own allocation; the
        // advice changes only the page size backing it.
        #[cfg(target_os = "linux")]
        unsafe { libc::madvise(start as *mut libc::c_void, end - start, libc::MADV_HUGEPAGE) };
    }
    values.resize(n, value);
    values
}

/// Ask the CPU to bring every cache line of `row` towards L1.
#[inline(always)]
fn prefetch_row(row: &[Fe]) {
    #[cfg(target_arch = "x86_64")]
    {
        let start = row.as_ptr() as *const i8;
        let bytes = std::mem::size_of_val(row);
        let mut offset = 0;
        while offset < bytes {
            // SAFETY: a prefetch is a hint that never faults; the address lies
            // inside `row` (SSE is part of the x86-64 baseline).
            unsafe {
                std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(
                    start.add(offset),
                )
            };
            offset += 64;
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = row;
}

/// Prefetch the rows `op` will read or write: its weight row (or terminal
/// row) and, for a product, its coefficient's window row.
#[inline(always)]
fn prefetch_op(
    op: super::Op,
    weights: &[Fe],
    terminals: &[Fe],
    polynomials: &Polynomials<'_>,
    width: usize,
) {
    let slot = op.slot();
    let tag = op.tag();
    let rows = match tag {
        OpTag::TermNew | OpTag::TermAdd | OpTag::TermCancel => terminals,
        _ => weights,
    };
    if let Some(row) = rows.get(slot * width..(slot + 1) * width) {
        prefetch_row(row);
    }
    let product = !matches!(tag, OpTag::Pop | OpTag::Cancel | OpTag::TermCancel);
    if product && !op.coefficient().is_constant() {
        polynomials.prefetch(op.coefficient().index(), width);
    }
}

/// Astra proposal 3: `RUSTRED_REPLAY_PRODUCT_CACHE` entries (0 = off).
pub(super) fn product_cache_entries() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("RUSTRED_REPLAY_PRODUCT_CACHE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    })
}

/// Evaluate the trace at `points` (distinct, Montgomery form) modulo `field`.
/// replay-io-simd-u32: with `RUSTRED_REPLAY_U32` on and a prime below 2³¹,
/// or `RUSTRED_REPLAY_OPS_IO` other than mmap, the block-wise lane engine
/// (`lane.rs`, the same batch bit for bit); otherwise [`replay_default`].
pub(super) fn replay(
    trace: &Trace,
    field: &Zp64,
    points: &[Fe],
) -> Result<ReplayBatch, ReplayError> {
    if super::lane::wanted(field) {
        return super::lane::replay_one(trace, field, points);
    }
    replay_default(trace, field, points)
}

/// The default replay: one pass over the ops (memory or mapping) on 64-bit
/// words.
pub(super) fn replay_default(
    trace: &Trace,
    field: &Zp64,
    points: &[Fe],
) -> Result<ReplayBatch, ReplayError> {
    let width = points.len();
    let mut good = vec![true; width];
    let constants = evaluate_constants(trace, field)?;
    let mut polynomials = Polynomials::new(trace, field, width);
    // memlow2 (A): a point becomes bad when the window evaluates a vanishing
    // denominator, possibly after a Cancel has read it; the Cancel verdicts
    // wait for the end of the batch (`nonzero[j]`: some cancelled slot was
    // nonzero at point j), when the bad points are those of the full table.
    let mut nonzero = vec![false; width];
    let mut references = 0u64;
    let zero = field.zero();
    let one = field.one();
    let mut weights = filled(trace.slots * width, zero);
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
    let ops: &[super::Op] = &trace.ops;
    let ahead = prefetch_distance();
    for (index, op) in ops.iter().enumerate() {
        if ahead > 0
            && let Some(next) = ops.get(index + ahead)
        {
            prefetch_op(*next, &weights, &terminals, &polynomials, width);
        }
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
                for (nonzero, value) in nonzero.iter_mut().zip(target) {
                    *nonzero |= !field.is_zero(value);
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
        let reference = op.coefficient();
        let coefficient = if reference.is_constant() {
            Coefficient::Constant(constants[reference.index()])
        } else {
            references += 1;
            Coefficient::Row(polynomials.row(reference.index(), field, points, &mut good)?)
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
    let window = polynomials.window;
    assert!(
        polynomials.evaluated == window.referenced() && references == window.references(),
        "the coefficient window does not match the trace's polynomial references"
    );
    // Polynomials no op references still mark the points where their
    // denominators vanish, as the full table did.
    let unreferenced = window.referenced()..trace.polynomials.len();
    for start in unreferenced.clone().step_by(CHUNK) {
        polynomials.evaluate(
            start..(start + CHUNK).min(unreferenced.end),
            field,
            points,
            &mut good,
            false,
        )?;
    }
    if nonzero
        .iter()
        .zip(&good)
        .any(|(nonzero, good)| *nonzero && *good)
    {
        return Err(ReplayError::ZeroDecision);
    }
    let total = progress.started.elapsed().as_secs_f64();
    let table = &polynomials.seconds;
    if progress_enabled() {
        eprintln!(
            "rustred replay: sampled ({width} points) batch done: {} coefficient rows ({} polynomials), \
             polynomial evaluation {:.2} s, total {total:.2} s",
            window.row_count(),
            trace.polynomials.len(),
            table.total(),
        );
    }
    // memlow1 (coordinator 2026-12-03): the coefficient table's share of the
    // batch (`RUSTRED_ORDERED_MODULAR_STATS` only); with the window, the
    // evaluation is interleaved with the ops (`table_seconds` is its sum).
    if super::statistics_requested() {
        super::report_line(&format!(
            "{{\"stage\":\"batch\",\"points\":{width},\"polynomials\":{},\"window_rows\":{},\"constants\":{},\
             \"dense_coefficients\":{},\"ops\":{},\"table_seconds\":{:.3},\"reduce_seconds\":{:.3},\
             \"horner_seconds\":{:.3},\"invert_seconds\":{:.3},\"pass_seconds\":{:.3}}}",
            trace.polynomials.len(),
            window.row_count(),
            trace.constants.len(),
            table.coefficients,
            trace.ops.len(),
            table.total(),
            table.reduce,
            table.horner,
            table.invert,
            total - table.total(),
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
    use symbolica::domains::Field;
    use symbolica::domains::finite_field::FiniteFieldCore;
    use symbolica::prelude::Integer;

    use super::super::field::DenseRational;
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
            window: Default::default(),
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

    /// The replay before memlow2 (A), as a reference: every polynomial
    /// evaluated before the op loop (one table, one batch inversion), the
    /// Cancel checks at the good points as they come.
    fn full_table_replay(
        trace: &Trace,
        field: &Zp64,
        points: &[Fe],
    ) -> Result<ReplayBatch, ReplayError> {
        let width = points.len();
        let mut good = vec![true; width];
        let constants = evaluate_constants(trace, field)?;
        let mut values = vec![field.zero(); trace.polynomials.len() * width];
        let mut inverses = values.clone();
        for index in 0..trace.polynomials.len() {
            // the pushed integers, reduced one by one (not through the
            // table's word decoding)
            let rational = trace.polynomials.dense(index);
            let numerator: Vec<Fe> = rational
                .numerator
                .iter()
                .map(|c| reduce(field, c))
                .collect();
            let denominator: Vec<Fe> = rational
                .denominator
                .iter()
                .map(|c| reduce(field, c))
                .collect();
            for (j, x) in points.iter().enumerate() {
                values[index * width + j] = horner(field, &numerator, *x);
                inverses[index * width + j] = horner(field, &denominator, *x);
            }
        }
        batch_invert(field, &mut inverses, |position| {
            good[position % width] = false
        });
        for (value, inverse) in values.iter_mut().zip(&inverses) {
            *value = field.mul(&*value, inverse);
        }
        let kernel = Kernel::new(field);
        let mut weights = vec![field.zero(); trace.slots * width];
        let mut terminals = vec![field.zero(); trace.terminal_slots * width];
        let mut active = vec![field.zero(); width];
        let unit = vec![field.one(); width];
        let mut cancel_checks = 0;
        for op in trace.ops.iter() {
            let (tag, slot) = (op.tag(), op.slot());
            match tag {
                OpTag::Pop => {
                    active.copy_from_slice(&weights[slot * width..(slot + 1) * width]);
                    continue;
                }
                OpTag::Cancel | OpTag::TermCancel => {
                    let target = if tag == OpTag::Cancel {
                        &weights
                    } else {
                        &terminals
                    };
                    cancel_checks += 1;
                    if target[slot * width..(slot + 1) * width]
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
                OpTag::Init | OpTag::New | OpTag::Add => {
                    &mut weights[slot * width..(slot + 1) * width]
                }
                _ => &mut terminals[slot * width..(slot + 1) * width],
            };
            let assign = matches!(tag, OpTag::Init | OpTag::New | OpTag::TermNew);
            let index = op.coefficient().index();
            let coefficient = if op.coefficient().is_constant() {
                Coefficient::Constant(constants[index])
            } else {
                Coefficient::Row(&values[index * width..(index + 1) * width])
            };
            kernel.apply(field, destination, source, coefficient, assign);
        }
        Ok(ReplayBatch {
            values: terminals,
            good,
            cancel_checks,
        })
    }

    /// Both replays give the same field elements at every point (good and
    /// bad), the same mask and checks, or the same error.
    fn assert_same(trace: &Trace, field: &Zp64, points: &[Fe]) -> &'static str {
        match (
            replay(trace, field, points),
            full_table_replay(trace, field, points),
        ) {
            (Ok(windowed), Ok(full)) => {
                assert_eq!(windowed.values, full.values);
                assert_eq!(windowed.good, full.good);
                assert_eq!(windowed.cancel_checks, full.cancel_checks);
                if windowed.good.iter().all(|good| *good) {
                    "ok"
                } else {
                    "ok with bad points"
                }
            }
            (Err(ReplayError::ZeroDecision), Err(ReplayError::ZeroDecision)) => "zero decision",
            (Err(ReplayError::BadPrime), Err(ReplayError::BadPrime)) => "bad prime",
            _ => panic!("the windowed and the full-table replay disagree"),
        }
    }

    fn dense(numerator: &[i64], denominator: &[i64]) -> DenseRational {
        DenseRational {
            numerator: numerator.iter().map(|&c| Integer::from(c)).collect(),
            denominator: denominator.iter().map(|&c| Integer::from(c)).collect(),
        }
    }

    fn elements(field: &Zp64, values: &[u64]) -> Vec<Fe> {
        values.iter().map(|&x| field.to_element(x)).collect()
    }

    /// THE TRAP of the window: a Cancel reads a slot that is nonzero only at
    /// a point which a polynomial used AFTER the Cancel makes bad. The full
    /// table knew the point was bad and passed; the windowed replay learns it
    /// later and must pass too (deferred verdict). With one more good point
    /// where the slot is nonzero, both refuse.
    #[test]
    fn a_point_made_bad_after_a_cancel_gives_the_full_table_verdict() {
        let polynomial = |index: u32| CoefRef(index);
        let constant = |index: u32| CoefRef(index | CONSTANT_FLAG);
        let trace = Trace {
            ops: vec![
                Op::new(OpTag::Init, 0, constant(0)),      // w0 = 1
                Op::new(OpTag::Pop, 0, constant(0)),       // A = 1
                Op::new(OpTag::New, 1, polynomial(0)),     // w1 = d - 7
                Op::new(OpTag::Cancel, 1, constant(0)),    // "w1 = 0": only true at d = 7
                Op::new(OpTag::TermNew, 0, polynomial(1)), // t0 = 1 / (d - 5): d = 5 is bad
            ]
            .into(),
            constants: vec![(Integer::one(), Integer::one())],
            polynomials: vec![dense(&[-7, 1], &[1]), dense(&[1], &[-5, 1])].into(),
            slots: 2,
            terminal_slots: 1,
            phase_starts: vec![],
            window: Default::default(),
        };
        let field = Zp64::new(1_000_000_007);
        let points = elements(&field, &[5, 7]);
        let Ok(batch) = replay(&trace, &field, &points) else {
            panic!("the windowed replay refused a cancellation at a bad point");
        };
        assert_eq!(batch.good, [false, true]);
        assert_eq!(
            batch.values,
            [field.zero(), field.inv(&field.to_element(2))]
        );
        assert_eq!(assert_same(&trace, &field, &points), "ok with bad points");
        // d = 9 is good and w1 = 2 there: a wrong erasure, refused by both.
        let points = elements(&field, &[5, 7, 9]);
        assert!(matches!(
            replay(&trace, &field, &points),
            Err(ReplayError::ZeroDecision)
        ));
        assert_eq!(assert_same(&trace, &field, &points), "zero decision");
    }

    /// Random programs over many polynomials (several chunks, reused rows,
    /// first uses out of index order, unreferenced polynomials, poles at
    /// sample points, a denominator content divisible by the prime): the
    /// windowed replay equals the full-table replay at every point.
    #[test]
    fn the_windowed_table_equals_the_full_table() {
        use rand::{Rng, SeedableRng, rngs::StdRng};
        let prime = 1_000_000_007u64;
        let field = Zp64::new(prime);
        let mut rng = StdRng::seed_from_u64(11);
        let mut outcomes = std::collections::BTreeMap::new();
        for case in 0..12 {
            let count = 600 + 97 * case;
            let mut polynomials: Vec<DenseRational> = (0..count)
                .map(|_| {
                    let numerator: Vec<i64> = (0..rng.random_range(1..5))
                        .map(|_| rng.random_range(-9..10))
                        .collect();
                    // (d - r) (d + s) with small roots: poles at points 2..12
                    let r = rng.random_range(2..400);
                    let s = rng.random_range(1..9);
                    let denominator = [-r * s, s - r, 1];
                    let mut numerator = numerator;
                    if numerator.iter().all(|&c| c == 0) {
                        numerator[0] = 1;
                    }
                    dense(&numerator, &denominator)
                })
                .collect();
            if case % 3 == 2 {
                // a denominator whose content is the prime: every point bad
                polynomials[count / 2] = dense(&[1, 1], &[0, prime as i64]);
            }
            let slots = 12;
            let terminals = 3;
            let mut ops = vec![
                Op::new(OpTag::Init, 0, CoefRef(CONSTANT_FLAG)),
                Op::new(OpTag::Pop, 0, CoefRef(CONSTANT_FLAG)),
            ];
            // first uses roughly in index order, sometimes not (case % 2);
            // the last tenth never referenced
            let referenced = count - count / 10;
            for step in 0..6 * count {
                let index: usize = if case % 2 == 0 {
                    (step / 6 + rng.random_range(0..3)).min(referenced - 1)
                } else {
                    rng.random_range(0..referenced)
                };
                let index = index as u32;
                let reference = if rng.random_range(0..8) == 0 {
                    CoefRef(CONSTANT_FLAG | rng.random_range(0..2))
                } else {
                    CoefRef(index)
                };
                let op = match rng.random_range(0..10) {
                    0 => Op::new(
                        OpTag::Pop,
                        rng.random_range(0..slots),
                        CoefRef(CONSTANT_FLAG),
                    ),
                    1 => Op::new(OpTag::New, rng.random_range(0..slots), reference),
                    2 => Op::new(OpTag::TermAdd, rng.random_range(0..terminals), reference),
                    _ => Op::new(OpTag::Add, rng.random_range(0..slots), reference),
                };
                ops.push(op);
            }
            let trace = Trace {
                ops: ops.into(),
                constants: vec![
                    (Integer::from(3), Integer::from(2)),
                    (Integer::from(-5), Integer::one()),
                ],
                polynomials: polynomials.into(),
                slots: slots as usize,
                terminal_slots: terminals as usize,
                phase_starts: vec![],
                window: Default::default(),
            };
            for points in [
                elements(&field, &(20_000..20_013).collect::<Vec<_>>()),
                elements(&field, &(2..23).collect::<Vec<_>>()),
                elements(&field, &[3, 1000]),
            ] {
                *outcomes
                    .entry(assert_same(&trace, &field, &points))
                    .or_insert(0) += 1;
            }
            let window = trace.window();
            assert!(
                window.row_count() < count,
                "rows reused: {}",
                window.row_count()
            );
        }
        assert!(outcomes.contains_key("ok"), "{outcomes:?}");
        assert!(outcomes.contains_key("ok with bad points"), "{outcomes:?}");
    }

    /// memlow1's chunked-inversion test on the window: polynomials evaluated
    /// at their first use (in groups of whole rows, at most
    /// `INVERT_CHUNK_ELEMENTS` denominators, within window chunks) hold the
    /// direct quotients, including rows decoded from escaped integers, and a
    /// denominator vanishing in the last row marks exactly its point bad
    /// (its value stays zero); widths 1, 3, 16, 64 and 65537 (one row per
    /// inversion).
    #[test]
    fn the_window_gives_the_direct_quotients_and_the_bad_point_at_every_width() {
        let field = Zp64::new(1_000_000_007);
        for (width, rows) in [(1, 700), (3, 700), (16, 700), (64, 600), (65537, 3)] {
            // row k is (k + x + B) / (k + 1 - x) with B = 2^70 (an escaped,
            // multi-word integer) on every 7th row, else 0
            let big = Integer::from(1i64 << 35) * Integer::from(1i64 << 35);
            let polynomials: Vec<DenseRational> = (0..rows as u64)
                .map(|k| DenseRational {
                    numerator: vec![
                        if k % 7 == 0 {
                            Integer::from(k) + &big
                        } else {
                            Integer::from(k)
                        },
                        Integer::one(),
                    ],
                    denominator: vec![Integer::from(k + 1), Integer::from(-1i64)],
                })
                .collect();
            let ops: Vec<Op> = (0..rows as u32)
                .map(|k| Op::new(OpTag::TermAdd, 0, CoefRef(k)))
                .collect();
            let trace = Trace {
                ops: ops.into(),
                constants: vec![],
                polynomials: polynomials.into(),
                slots: 0,
                terminal_slots: 1,
                phase_starts: vec![],
                window: Default::default(),
            };
            // the last point is a pole of the last row only
            let mut xs: Vec<u64> = (0..width as u64 - 1).map(|j| 10_000_000 + j).collect();
            xs.push(rows as u64);
            let points: Vec<Fe> = xs.iter().map(|&x| field.to_element(x)).collect();
            let mut good = vec![true; width];
            let mut table = Polynomials::new(&trace, &field, width);
            let big = field.to_element(1u64 << 35);
            let big = field.mul(&big, &big);
            for k in 0..rows {
                let Ok(row) = table.row(k, &field, &points, &mut good) else {
                    panic!("evaluation failed");
                };
                for (j, &x) in xs.iter().enumerate() {
                    let mut numerator = field.to_element(k as u64 + x);
                    if k % 7 == 0 {
                        numerator = field.add(&numerator, &big);
                    }
                    let denominator =
                        field.sub(&field.to_element(k as u64 + 1), &field.to_element(x));
                    let expected = if field.is_zero(&denominator) {
                        field.zero()
                    } else {
                        field.mul(&numerator, &field.inv(&denominator))
                    };
                    assert_eq!(row[j], expected, "width {width} row {k} point {j}");
                }
            }
            assert_eq!(
                good.iter().filter(|good| !**good).count(),
                1,
                "width {width}"
            );
            assert!(!good[width - 1]);
        }
    }
}
