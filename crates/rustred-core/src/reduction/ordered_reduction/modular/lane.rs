//! replay-io-simd-u32: the block-wise replay engine behind three opt-in
//! levers of the sampled replay (every one off by default; the default
//! replay is `replay::replay`, unchanged):
//!
//! - Option A, `RUSTRED_REPLAY_SHARED_STREAM=1`: the batches of a replay
//!   wave run in lockstep over ONE read of the op stream ([`replay_lockstep`]):
//!   a reader thread fills a ring of op blocks, every batch (a "lane", one
//!   thread each) replays each block, and a block is reused once every lane
//!   is past it. The trace is read once per wave instead of once per batch,
//!   and the lanes share the block in the caches.
//! - Option B, `RUSTRED_REPLAY_OPS_IO=dontneed|stream` (`spill.rs`): how the
//!   op blocks are read (the mapping with the pages behind the slowest
//!   replay released, or `pread` without a mapping).
//! - Option C, `RUSTRED_REPLAY_U32=first|all`: a prime below 2³¹ replays on
//!   `u32` words (Montgomery, R = 2³², `simd::Kernel32`): half the bytes per
//!   point; the polynomial coefficients are still evaluated in Zp64 and
//!   converted, and the terminal values are converted back, so a lane's
//!   `ReplayBatch` is the Zp64 batch of the same prime bit for bit.
//!
//! A lane is the default replay cut at block boundaries: the same field
//! operations in the same order on the same values, the same checkpoints
//! (one per `checkpoint_interval` ops, counted across blocks), the same
//! deferred Cancel verdicts and the same final checks; its `ReplayBatch`
//! equals `replay::replay`'s for the same points bit for bit (tested, and
//! checked on the real trace by the width bench). The product cache
//! (`RUSTRED_REPLAY_PRODUCT_CACHE`) is not implemented here: with it set,
//! the default replay runs.
use std::sync::{Condvar, Mutex, RwLock};

use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
use symbolica::domains::{Ring, RingOps};

use super::field::{Fe, batch_invert_with, horner};
use super::replay::{self, ReplayBatch, ReplayError};
use super::simd::{Coefficient, Kernel, Kernel32, U32_PRIME_BOUND};
use super::spill::{OpsIo, ops_io};
use super::window::{CHUNK, Window};
use super::{Op, OpTag, Trace};
use crate::resources::{self, ResourceBudget, ResourceLimitError};

/// Option C: `RUSTRED_REPLAY_U32` (checked in `switches.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum U32Mode {
    /// The default: every prime on 64-bit words.
    Off,
    /// The first reconstruction prime is a 31-bit prime (`lift.rs`).
    First,
    /// Every reconstruction prime is a 31-bit prime.
    All,
    /// `All` with a corrupted conversion out of the 31-bit form (every
    /// terminal value doubled): a mutant control that the lift's 62-bit
    /// verification primes must refuse.
    Mutate,
}

impl U32Mode {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "" | "0" | "off" => Some(Self::Off),
            "first" => Some(Self::First),
            "all" => Some(Self::All),
            "mutate" => Some(Self::Mutate),
            _ => None,
        }
    }

    /// Leading reconstruction primes drawn below 2³¹ (`lift.rs`).
    pub(crate) fn small_primes(self) -> usize {
        match self {
            Self::Off => 0,
            Self::First => 1,
            Self::All | Self::Mutate => usize::MAX,
        }
    }
}

/// `RUSTRED_REPLAY_U32` (unset: off).
pub(crate) fn u32_mode() -> U32Mode {
    #[cfg(test)]
    if let Some(mode) = U32_TEST.with(std::cell::Cell::get) {
        return mode;
    }
    static MODE: std::sync::OnceLock<U32Mode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        std::env::var("RUSTRED_REPLAY_U32")
            .ok()
            .and_then(|text| U32Mode::parse(text.trim()))
            .unwrap_or(U32Mode::Off)
    })
}

#[cfg(test)]
thread_local! {
    /// Tests: the 31-bit mode of this thread (replaces the variable).
    pub(crate) static U32_TEST: std::cell::Cell<Option<U32Mode>> = const { std::cell::Cell::new(None) };
}

/// Option A: `RUSTRED_REPLAY_SHARED_STREAM=1` (checked in `switches.rs`).
pub(super) fn shared_stream() -> bool {
    #[cfg(test)]
    if let Some(on) = SHARED_TEST.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("RUSTRED_REPLAY_SHARED_STREAM").as_deref().map(str::trim),
            Ok("1" | "on" | "true")
        )
    })
}

#[cfg(test)]
thread_local! {
    pub(super) static SHARED_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Ops per block of the lanes (`RUSTRED_REPLAY_BLOCK_OPS`, default 2^20 =
/// 8 MB of ops).
pub(super) fn block_ops() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("RUSTRED_REPLAY_BLOCK_OPS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|&n: &usize| n > 0)
            .unwrap_or(1 << 20)
    })
}

/// Blocks of the shared ring (`RUSTRED_REPLAY_RING_BLOCKS`, default 4): how
/// far the reader may run ahead of the slowest lane.
pub(super) fn ring_blocks() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("RUSTRED_REPLAY_RING_BLOCKS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|&n: &usize| n >= 2)
            .unwrap_or(4)
    })
}

/// Whether `replay::replay` hands a batch to the lane engine: a 31-bit
/// prime under `RUSTRED_REPLAY_U32`, or an ops I/O mode other than mmap
/// (and no product cache).
pub(super) fn wanted(field: &Zp64) -> bool {
    if replay::product_cache_entries() > 0 {
        return false;
    }
    narrow_kernel(field).is_some() || ops_io() != OpsIo::Mmap
}

/// Option C: the 31-bit kernel of `field` when its prime is below 2³¹ and
/// `RUSTRED_REPLAY_U32` is on.
fn narrow_kernel(field: &Zp64) -> Option<Kernel32> {
    let mode = u32_mode();
    if mode == U32Mode::Off || field.get_prime() >= U32_PRIME_BOUND {
        return None;
    }
    Kernel32::new(field.get_prime()).map(|kernel| kernel.mutated(mode == U32Mode::Mutate))
}

/// The words a lane replays on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Words {
    /// 31-bit words when the prime is below 2³¹ and `RUSTRED_REPLAY_U32` is
    /// on, else 64-bit words.
    Auto,
    /// 64-bit words (`Fe`).
    Wide,
    /// 31-bit words when the prime is below 2³¹ (else 64-bit words),
    /// whatever `RUSTRED_REPLAY_U32` says (benches).
    Narrow,
}

impl Words {
    fn kernel(self, field: &Zp64) -> Option<Kernel32> {
        match self {
            Self::Auto => narrow_kernel(field),
            Self::Wide => None,
            Self::Narrow => Kernel32::new(field.get_prime()),
        }
    }
}

/// The element words of a lane and their arithmetic.
pub(super) trait Arith: Send + Sync {
    type E: Copy + Send + Sync + PartialEq + std::fmt::Debug + 'static;
    fn zero(&self) -> Self::E;
    fn is_zero(&self, x: &Self::E) -> bool;
    /// A Zp64 element (Montgomery form) as a word.
    fn from_fe(&self, x: Fe) -> Self::E;
    /// A word as the Zp64 element.
    fn to_fe(&self, x: Self::E) -> Fe;
    fn apply(&self, d: &mut [Self::E], s: &[Self::E], c: Coefficient<'_, Self::E>, assign: bool);
}

/// The 64-bit words of the default replay (`Fe`, the `simd::Kernel` paths).
pub(super) struct Arith64 {
    field: Zp64,
    kernel: Kernel,
}

impl Arith for Arith64 {
    type E = Fe;
    #[inline(always)]
    fn zero(&self) -> Fe {
        self.field.zero()
    }
    #[inline(always)]
    fn is_zero(&self, x: &Fe) -> bool {
        self.field.is_zero(x)
    }
    #[inline(always)]
    fn from_fe(&self, x: Fe) -> Fe {
        x
    }
    #[inline(always)]
    fn to_fe(&self, x: Fe) -> Fe {
        x
    }
    #[inline(always)]
    fn apply(&self, d: &mut [Fe], s: &[Fe], c: Coefficient<'_, Fe>, assign: bool) {
        self.kernel.apply(&self.field, d, s, c, assign);
    }
}

/// Option C: the 31-bit words (`simd::Kernel32`).
pub(super) struct Arith32 {
    kernel: Kernel32,
}

impl Arith for Arith32 {
    type E = u32;
    #[inline(always)]
    fn zero(&self) -> u32 {
        0
    }
    #[inline(always)]
    fn is_zero(&self, x: &u32) -> bool {
        *x == 0
    }
    #[inline(always)]
    fn from_fe(&self, x: Fe) -> u32 {
        self.kernel.from_fe(x)
    }
    #[inline(always)]
    fn to_fe(&self, x: u32) -> Fe {
        self.kernel.to_fe(x)
    }
    #[inline(always)]
    fn apply(&self, d: &mut [u32], s: &[u32], c: Coefficient<'_, u32>, assign: bool) {
        self.kernel.apply(d, s, c, assign);
    }
}

/// The windowed coefficient table of a lane (`replay::Polynomials` on words
/// `A::E`): every polynomial evaluated in Zp64 exactly as there (same
/// reduced integers, Horner, chunked batch inversion), then stored as a word.
struct Table<'t, A: Arith> {
    trace: &'t Trace,
    window: &'t Window,
    values: Vec<A::E>,
    evaluated: usize,
    reduced: Vec<Fe>,
    ends: Vec<(usize, usize)>,
    numerators: Vec<Fe>,
    denominators: Vec<Fe>,
    prefix: Vec<Fe>,
    reduce_seconds: f64,
    horner_seconds: f64,
    invert_seconds: f64,
    coefficients: usize,
}

impl<'t, A: Arith> Table<'t, A> {
    fn new(trace: &'t Trace, arith: &A, width: usize) -> Self {
        let window = trace.window();
        assert_eq!(
            window.ops(),
            trace.ops.len(),
            "the coefficient window was planned for another trace"
        );
        Self {
            trace,
            window,
            values: replay::filled(window.row_count() * width, arith.zero()),
            evaluated: 0,
            reduced: Vec::new(),
            ends: Vec::new(),
            numerators: Vec::new(),
            denominators: Vec::new(),
            prefix: Vec::new(),
            reduce_seconds: 0.0,
            horner_seconds: 0.0,
            invert_seconds: 0.0,
            coefficients: 0,
        }
    }

    #[inline]
    fn row(
        &mut self,
        polynomial: usize,
        field: &Zp64,
        arith: &A,
        points: &[Fe],
        good: &mut [bool],
    ) -> Result<&[A::E], ReplayError> {
        let width = points.len();
        let position = self.window.position(polynomial);
        if position >= self.evaluated {
            assert_eq!(
                position, self.evaluated,
                "a polynomial is used before the window's evaluation order reaches it"
            );
            let end = (position + CHUNK).min(self.window.referenced());
            self.evaluate(position..end, field, arith, points, good, true)?;
            self.evaluated = end;
        }
        let row = self.window.row(polynomial) * width;
        Ok(&self.values[row..row + width])
    }

    #[inline(always)]
    fn prefetch(&self, polynomial: usize, width: usize) {
        let row = self.window.row(polynomial);
        if let Some(values) = self.values.get(row * width..(row + 1) * width) {
            prefetch_slice(values);
        }
    }

    fn evaluate(
        &mut self,
        positions: std::ops::Range<usize>,
        field: &Zp64,
        arith: &A,
        points: &[Fe],
        good: &mut [bool],
        store: bool,
    ) -> Result<(), ReplayError> {
        resources::checkpoint().map_err(ReplayError::Stopped)?;
        let width = points.len();
        let rows = (replay::INVERT_CHUNK_ELEMENTS / width.max(1)).max(1);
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
            self.numerators.clear();
            let mut from = 0;
            for &(numerator_end, denominator_end) in &self.ends {
                if store {
                    let numerator = &self.reduced[from..numerator_end];
                    self.numerators
                        .extend(points.iter().map(|x| horner(field, numerator, *x)));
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
                        self.values[row + j] = arith.from_fe(field.mul(
                            &self.numerators[column + j],
                            &self.denominators[column + j],
                        ));
                    }
                }
            }
            let inverted_at = std::time::Instant::now();
            self.reduce_seconds += (reduced_at - began).as_secs_f64();
            self.horner_seconds += (evaluated_at - reduced_at).as_secs_f64();
            self.invert_seconds += (inverted_at - evaluated_at).as_secs_f64();
            self.coefficients += self.reduced.len();
            start = end;
        }
        Ok(())
    }
}

/// Ask the CPU to bring every cache line of `row` towards L1.
#[inline(always)]
fn prefetch_slice<E>(row: &[E]) {
    #[cfg(target_arch = "x86_64")]
    {
        let start = row.as_ptr() as *const i8;
        let bytes = std::mem::size_of_val(row);
        let mut offset = 0;
        while offset < bytes {
            // SAFETY: a prefetch is a hint that never faults; the address lies
            // inside `row`.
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

/// One batch of points replayed block by block.
pub(super) struct Lane<'t, A: Arith> {
    trace: &'t Trace,
    field: Zp64,
    arith: A,
    points: Vec<Fe>,
    width: usize,
    good: Vec<bool>,
    nonzero: Vec<bool>,
    constants: Vec<A::E>,
    table: Table<'t, A>,
    weights: Vec<A::E>,
    terminals: Vec<A::E>,
    active: Vec<A::E>,
    unit: Vec<A::E>,
    cancel_checks: usize,
    references: u64,
    interval: usize,
    countdown: usize,
    done: usize,
    ahead: usize,
    progress: replay::Progress,
}

impl<'t, A: Arith> Lane<'t, A> {
    fn new(trace: &'t Trace, field: &Zp64, arith: A, points: &[Fe], kind: &str) -> Result<Self, ReplayError> {
        let width = points.len();
        let constants = replay::evaluate_constants(trace, field)?
            .into_iter()
            .map(|c| arith.from_fe(c))
            .collect();
        let table = Table::new(trace, &arith, width);
        let zero = arith.zero();
        let one = arith.from_fe(field.one());
        let interval = replay::checkpoint_interval(width);
        Ok(Self {
            trace,
            field: field.clone(),
            points: points.to_vec(),
            width,
            good: vec![true; width],
            nonzero: vec![false; width],
            constants,
            table,
            weights: replay::filled(trace.slots * width, zero),
            terminals: vec![zero; trace.terminal_slots * width],
            active: vec![zero; width],
            unit: vec![one; width],
            cancel_checks: 0,
            references: 0,
            interval,
            countdown: interval,
            done: 0,
            ahead: replay::prefetch_distance(),
            progress: replay::Progress::new(format!("{kind} ({width} points)"), trace.ops.len()),
            arith,
        })
    }

    /// Replay the next block of ops.
    fn run(&mut self, ops: &[Op]) -> Result<(), ReplayError> {
        let width = self.width;
        let Self {
            field,
            arith,
            points,
            good,
            nonzero,
            constants,
            table,
            weights,
            terminals,
            active,
            unit,
            cancel_checks,
            references,
            interval,
            countdown,
            done,
            ahead,
            progress,
            ..
        } = self;
        for (k, op) in ops.iter().enumerate() {
            if *ahead > 0
                && let Some(next) = ops.get(k + *ahead)
            {
                let slot = next.slot();
                let tag = next.tag();
                let rows = match tag {
                    OpTag::TermNew | OpTag::TermAdd | OpTag::TermCancel => &terminals[..],
                    _ => &weights[..],
                };
                if let Some(row) = rows.get(slot * width..(slot + 1) * width) {
                    prefetch_slice(row);
                }
                if !matches!(tag, OpTag::Pop | OpTag::Cancel | OpTag::TermCancel)
                    && !next.coefficient().is_constant()
                {
                    table.prefetch(next.coefficient().index(), width);
                }
            }
            *countdown -= 1;
            if *countdown == 0 {
                *countdown = *interval;
                resources::checkpoint().map_err(ReplayError::Stopped)?;
                progress.at(*done + k);
            }
            let tag = op.tag();
            let slot = op.slot();
            match tag {
                OpTag::Pop => {
                    active.copy_from_slice(&weights[slot * width..(slot + 1) * width]);
                    continue;
                }
                OpTag::Cancel | OpTag::TermCancel => {
                    let target = if tag == OpTag::Cancel {
                        &weights[slot * width..(slot + 1) * width]
                    } else {
                        &terminals[slot * width..(slot + 1) * width]
                    };
                    *cancel_checks += 1;
                    for (nonzero, value) in nonzero.iter_mut().zip(target) {
                        *nonzero |= !arith.is_zero(value);
                    }
                    continue;
                }
                _ => {}
            }
            let source: &[A::E] = if tag == OpTag::Init { unit } else { active };
            let destination = match tag {
                OpTag::Init | OpTag::New | OpTag::Add => {
                    &mut weights[slot * width..(slot + 1) * width]
                }
                _ => &mut terminals[slot * width..(slot + 1) * width],
            };
            let assign = matches!(tag, OpTag::Init | OpTag::New | OpTag::TermNew);
            let reference = op.coefficient();
            let coefficient = if reference.is_constant() {
                Coefficient::Constant(constants[reference.index()])
            } else {
                *references += 1;
                Coefficient::Row(table.row(reference.index(), field, arith, points, good)?)
            };
            arith.apply(destination, source, coefficient, assign);
        }
        *done += ops.len();
        Ok(())
    }

    /// The batch after its last block (the default replay's end checks).
    fn finish(mut self) -> Result<ReplayBatch, ReplayError> {
        let window = self.table.window;
        assert!(
            self.done == self.trace.ops.len(),
            "a lane finished after {} of {} ops",
            self.done,
            self.trace.ops.len()
        );
        assert!(
            self.table.evaluated == window.referenced() && self.references == window.references(),
            "the coefficient window does not match the trace's polynomial references"
        );
        let unreferenced = window.referenced()..self.trace.polynomials.len();
        for start in unreferenced.clone().step_by(CHUNK) {
            self.table.evaluate(
                start..(start + CHUNK).min(unreferenced.end),
                &self.field,
                &self.arith,
                &self.points,
                &mut self.good,
                false,
            )?;
        }
        if self
            .nonzero
            .iter()
            .zip(&self.good)
            .any(|(nonzero, good)| *nonzero && *good)
        {
            return Err(ReplayError::ZeroDecision);
        }
        let width = self.width;
        let table = &self.table;
        let table_seconds = table.reduce_seconds + table.horner_seconds + table.invert_seconds;
        let total = self.progress.seconds();
        if replay::progress_enabled() {
            eprintln!(
                "rustred replay: sampled ({width} points) batch done: {} coefficient rows ({} polynomials), \
                 polynomial evaluation {:.2} s, total {total:.2} s ({}-bit words)",
                window.row_count(),
                self.trace.polynomials.len(),
                table_seconds,
                8 * std::mem::size_of::<A::E>(),
            );
        }
        if super::statistics_requested() {
            super::report_line(&format!(
                "{{\"stage\":\"batch\",\"points\":{width},\"polynomials\":{},\"window_rows\":{},\"constants\":{},\
                 \"dense_coefficients\":{},\"ops\":{},\"table_seconds\":{:.3},\"reduce_seconds\":{:.3},\
                 \"horner_seconds\":{:.3},\"invert_seconds\":{:.3},\"pass_seconds\":{:.3},\"word_bits\":{}}}",
                self.trace.polynomials.len(),
                window.row_count(),
                self.trace.constants.len(),
                table.coefficients,
                self.trace.ops.len(),
                table_seconds,
                table.reduce_seconds,
                table.horner_seconds,
                table.invert_seconds,
                total - table_seconds,
                8 * std::mem::size_of::<A::E>(),
            ));
        }
        let arith = &self.arith;
        Ok(ReplayBatch {
            values: self.terminals.iter().map(|&x| arith.to_fe(x)).collect(),
            good: self.good,
            cancel_checks: self.cancel_checks,
        })
    }
}

/// A lane on 64-bit or (Option C) 31-bit words.
pub(super) enum AnyLane<'t> {
    Wide(Lane<'t, Arith64>),
    Narrow(Lane<'t, Arith32>),
}

impl<'t> AnyLane<'t> {
    /// The lane of `points` modulo `field` on `words`.
    pub(super) fn new(
        trace: &'t Trace,
        field: &Zp64,
        points: &[Fe],
        words: Words,
    ) -> Result<Self, ReplayError> {
        Ok(match words.kernel(field) {
            Some(kernel) => Self::Narrow(Lane::new(trace, field, Arith32 { kernel }, points, "sampled u32")?),
            None => Self::Wide(Lane::new(
                trace,
                field,
                Arith64 {
                    field: field.clone(),
                    kernel: Kernel::new(field),
                },
                points,
                "sampled lane",
            )?),
        })
    }

    /// Tests: the lane on 31-bit words with the kernel of `path`.
    #[cfg(test)]
    pub(super) fn narrow(
        trace: &'t Trace,
        field: &Zp64,
        points: &[Fe],
        path: super::simd::Path,
    ) -> Result<Self, ReplayError> {
        let kernel = Kernel32::with_path(field.get_prime(), path).expect("a 31-bit prime");
        Ok(Self::Narrow(Lane::new(trace, field, Arith32 { kernel }, points, "test u32")?))
    }

    pub(super) fn run(&mut self, ops: &[Op]) -> Result<(), ReplayError> {
        match self {
            Self::Wide(lane) => lane.run(ops),
            Self::Narrow(lane) => lane.run(ops),
        }
    }

    pub(super) fn finish(self) -> Result<ReplayBatch, ReplayError> {
        match self {
            Self::Wide(lane) => lane.finish(),
            Self::Narrow(lane) => lane.finish(),
        }
    }
}

/// A read error of the trace, as a stop of the replay (the request fails
/// with the message; the trace and the saved state are kept).
fn read_stop(e: std::io::Error) -> ReplayError {
    ReplayError::Stopped(ResourceLimitError::MonitorUnavailable {
        resource: "trace read",
        message: format!("reading the spilled trace failed: {e}"),
    })
}

/// One batch on the lane engine, reading the ops with `RUSTRED_REPLAY_OPS_IO`
/// (the replay of `replay::replay` when [`wanted`]).
pub(super) fn replay_one(trace: &Trace, field: &Zp64, points: &[Fe]) -> Result<ReplayBatch, ReplayError> {
    replay_blocks(trace, field, points, ops_io(), block_ops(), Words::Auto)
}

/// [`replay_one`] with an explicit I/O mode and block (tests, benches).
pub(super) fn replay_blocks(
    trace: &Trace,
    field: &Zp64,
    points: &[Fe],
    io: OpsIo,
    block: usize,
    words: Words,
) -> Result<ReplayBatch, ReplayError> {
    let mut lane = AnyLane::new(trace, field, points, words)?;
    let mut reader = trace.ops.reader(io, block);
    while let Some(ops) = reader.next_block().map_err(read_stop)? {
        lane.run(ops)?;
    }
    lane.finish()
}

/// The ring of op blocks shared by the lanes of a lockstep wave.
struct OpRing {
    slots: Vec<RwLock<Vec<Op>>>,
    state: Mutex<RingState>,
    changed: Condvar,
}

struct RingState {
    /// Blocks filled so far (block `b` sits in slot `b % slots`).
    filled: usize,
    /// Blocks every lane has finished (`usize::MAX`: the lane left).
    finished: Vec<usize>,
    /// A lane stopped on a refused checkpoint or a read failed: every lane
    /// and the reader stop at their next wait.
    abort: bool,
    /// The reader's error, if any.
    read_error: Option<String>,
}

impl OpRing {
    fn lock(&self) -> std::sync::MutexGuard<'_, RingState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl RingState {
    fn slowest(&self) -> usize {
        self.finished.iter().copied().min().unwrap_or(usize::MAX)
    }
}

/// A lane's result and the CPU seconds of its thread.
pub(super) type LaneResult = (Result<ReplayBatch, ReplayError>, f64);

/// Option A: replay the batches `jobs` (field, points) together in lockstep
/// over one read of the op stream, one thread per lane plus one reader, the
/// threads running inside `budget` (the executor's captured budgets).
/// Returns each job's result in order (equal to `replay::replay`'s for the
/// same field and points) with its thread's CPU seconds.
pub(super) fn replay_lockstep(
    trace: &Trace,
    jobs: &[(&Zp64, &[Fe])],
    budget: &ResourceBudget,
) -> Vec<LaneResult> {
    replay_lockstep_with(trace, jobs, budget, ops_io(), block_ops(), ring_blocks(), Words::Auto)
}

/// [`replay_lockstep`] with an explicit I/O mode, block, ring and words.
pub(super) fn replay_lockstep_with(
    trace: &Trace,
    jobs: &[(&Zp64, &[Fe])],
    budget: &ResourceBudget,
    io: OpsIo,
    block: usize,
    slots: usize,
    words: Words,
) -> Vec<LaneResult> {
    // The window is planned once, before the lanes start (it reads the
    // whole trace).
    let _ = trace.window();
    let total = trace.ops.len();
    let blocks = total.div_ceil(block.max(1));
    let slots = slots.max(2).min(blocks.max(2));
    let ring = OpRing {
        slots: (0..slots).map(|_| RwLock::new(Vec::new())).collect(),
        state: Mutex::new(RingState {
            filled: 0,
            finished: vec![0; jobs.len()],
            abort: false,
            read_error: None,
        }),
        changed: Condvar::new(),
    };
    std::thread::scope(|scope| {
        // the reader: fills block b once every lane has finished block b - slots
        let reader = scope.spawn(|| {
            budget.run_captured(|| {
                let mut source = trace.ops.reader(io, block);
                for b in 0..blocks {
                    {
                        let mut state = ring.lock();
                        while !state.abort && b >= slots && state.slowest() < b + 1 - slots {
                            state = ring
                                .changed
                                .wait(state)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        if state.abort {
                            return;
                        }
                    }
                    let next = source.next_block();
                    {
                        let mut slot = ring.slots[b % slots]
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        match next {
                            Ok(Some(ops)) => {
                                slot.clear();
                                slot.extend_from_slice(ops);
                            }
                            Ok(None) => {
                                let mut state = ring.lock();
                                state.read_error = Some(format!(
                                    "the trace ended at op {} of {total}",
                                    source.position()
                                ));
                                state.abort = true;
                                ring.changed.notify_all();
                                return;
                            }
                            Err(e) => {
                                let mut state = ring.lock();
                                state.read_error = Some(format!("reading the spilled trace failed: {e}"));
                                state.abort = true;
                                ring.changed.notify_all();
                                return;
                            }
                        }
                    }
                    let mut state = ring.lock();
                    state.filled = b + 1;
                    ring.changed.notify_all();
                }
            })
        });
        let lanes: Vec<_> = jobs
            .iter()
            .enumerate()
            .map(|(index, &(field, points))| {
                let ring = &ring;
                scope.spawn(move || {
                    let begun = super::CpuClock::Thread.seconds();
                    let result = budget.run_captured(|| {
                        let leave = |ring: &OpRing, abort: bool| {
                            let mut state = ring.lock();
                            state.finished[index] = usize::MAX;
                            state.abort |= abort;
                            ring.changed.notify_all();
                        };
                        let mut lane = match AnyLane::new(trace, field, points, words) {
                            Ok(lane) => lane,
                            Err(e) => {
                                leave(ring, false);
                                return Err(e);
                            }
                        };
                        for b in 0..blocks {
                            {
                                let mut state = ring.lock();
                                while !state.abort && state.filled <= b {
                                    state = ring
                                        .changed
                                        .wait(state)
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                }
                                if state.abort && state.filled <= b {
                                    let error = state.read_error.clone();
                                    drop(state);
                                    leave(ring, true);
                                    return Err(match error {
                                        Some(message) => read_stop(std::io::Error::other(message)),
                                        None => ReplayError::Stopped(ResourceLimitError::MonitorUnavailable {
                                            resource: "shared replay",
                                            message: "another lane of the wave stopped".into(),
                                        }),
                                    });
                                }
                            }
                            let outcome = {
                                let slot = ring.slots[b % slots]
                                    .read()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                lane.run(&slot)
                            };
                            if let Err(e) = outcome {
                                leave(ring, true);
                                return Err(e);
                            }
                            let mut state = ring.lock();
                            state.finished[index] = b + 1;
                            ring.changed.notify_all();
                        }
                        leave(ring, false);
                        lane.finish()
                    });
                    (result, super::CpuClock::Thread.seconds() - begun)
                })
            })
            .collect();
        let results: Vec<_> = lanes
            .into_iter()
            .map(|lane| lane.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect();
        reader
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        results
    })
}

#[cfg(test)]
mod tests {
    use symbolica::domains::finite_field::FiniteFieldCore;
    use symbolica::prelude::Integer;

    use super::super::field::DenseRational;
    use super::super::simd::Path;
    use super::super::{CONSTANT_FLAG, CoefRef};
    use super::*;

    fn dense(numerator: &[i64], denominator: &[i64]) -> DenseRational {
        DenseRational {
            numerator: numerator.iter().map(|&c| Integer::from(c)).collect(),
            denominator: denominator.iter().map(|&c| Integer::from(c)).collect(),
        }
    }

    /// A random program over `count` polynomials with poles at small points
    /// and a Cancel of an exactly-zero slot (as `replay.rs`'s window test).
    pub(crate) fn random_trace(seed: u64, count: usize, prime: u64) -> Trace {
        use rand::{Rng, SeedableRng, rngs::StdRng};
        let mut rng = StdRng::seed_from_u64(seed);
        let polynomials: Vec<DenseRational> = (0..count)
            .map(|_| {
                let mut numerator: Vec<i64> = (0..rng.random_range(1..5))
                    .map(|_| rng.random_range(-9..10))
                    .collect();
                if numerator.iter().all(|&c| c == 0) {
                    numerator[0] = 1;
                }
                let r = rng.random_range(2..400);
                let s = rng.random_range(1..9);
                dense(&numerator, &[-r * s, s - r, 1])
            })
            .collect();
        let _ = prime;
        let slots = 12u32;
        let terminals = 3u32;
        // every working slot initialised (nonzero values everywhere)
        let mut ops: Vec<Op> = (0..slots - 1)
            .map(|slot| Op::new(OpTag::Init, slot, CoefRef(CONSTANT_FLAG | (slot % 2))))
            .collect();
        ops.extend([
            Op::new(OpTag::Pop, 0, CoefRef(CONSTANT_FLAG)),
            // w11 = 3/2 w0 - 3/2 w0 = 0 exactly: a valid Cancel
            Op::new(OpTag::New, 11, CoefRef(CONSTANT_FLAG)),
            Op::new(OpTag::Add, 11, CoefRef(CONSTANT_FLAG | 2)),
            Op::new(OpTag::Cancel, 11, CoefRef(CONSTANT_FLAG)),
        ]);
        let referenced = count - count / 10;
        for step in 0..6 * count {
            let index = ((step / 6 + rng.random_range(0..3)).min(referenced - 1)) as u32;
            let reference = if rng.random_range(0..8) == 0 {
                CoefRef(CONSTANT_FLAG | rng.random_range(0..2))
            } else {
                CoefRef(index)
            };
            let op = match rng.random_range(0..10) {
                0 => Op::new(OpTag::Pop, rng.random_range(0..slots - 1), CoefRef(CONSTANT_FLAG)),
                1 => Op::new(OpTag::New, rng.random_range(0..slots - 1), reference),
                2 => Op::new(OpTag::TermAdd, rng.random_range(0..terminals), reference),
                3 => Op::new(OpTag::TermNew, rng.random_range(0..terminals), reference),
                _ => Op::new(OpTag::Add, rng.random_range(0..slots - 1), reference),
            };
            ops.push(op);
        }
        Trace {
            ops: ops.into(),
            constants: vec![
                (Integer::from(3), Integer::from(2)),
                (Integer::from(-5), Integer::from(7)),
                (Integer::from(-3), Integer::from(2)),
            ],
            polynomials: polynomials.into(),
            slots: slots as usize,
            terminal_slots: terminals as usize,
            phase_starts: vec![],
            window: Default::default(),
        }
    }

    fn elements(field: &Zp64, values: &[u64]) -> Vec<Fe> {
        values.iter().map(|&x| field.to_element(x)).collect()
    }

    fn same(a: &Result<ReplayBatch, ReplayError>, b: &Result<ReplayBatch, ReplayError>) -> &'static str {
        match (a, b) {
            (Ok(a), Ok(b)) => {
                // the values at good points are not all zero (a test that
                // compares zeros compares nothing)
                if b.good.iter().any(|g| *g) {
                    assert!(b.values.iter().any(fe_nonzero), "the reference values are all zero");
                }
                assert_eq!(a.values, b.values);
                assert_eq!(a.good, b.good);
                assert_eq!(a.cancel_checks, b.cancel_checks);
                if a.good.iter().all(|g| *g) { "ok" } else { "ok with bad points" }
            }
            (Err(ReplayError::ZeroDecision), Err(ReplayError::ZeroDecision)) => "zero decision",
            (Err(ReplayError::BadPrime), Err(ReplayError::BadPrime)) => "bad prime",
            _ => panic!("the replays disagree"),
        }
    }

    fn fe_nonzero(v: &Fe) -> bool {
        super::super::simd::fe_bits(*v) != 0
    }

    fn run_blocks(lane: &mut AnyLane<'_>, ops: &[Op], block: usize) {
        for chunk in ops.chunks(block) {
            if lane.run(chunk).is_err() {
                return;
            }
        }
    }

    /// The lane engine on 64-bit words equals the default replay bit for
    /// bit, whatever the block size (1 op, odd sizes, the whole trace), with
    /// good and bad points.
    #[test]
    fn a_wide_lane_equals_the_default_replay_at_every_block_size() {
        let field = Zp64::new(4611686018427388039);
        let mut outcomes = std::collections::BTreeSet::new();
        for case in 0..4 {
            let trace = random_trace(100 + case, 700 + 131 * case as usize, field.get_prime());
            for points in [
                elements(&field, &(2..23).collect::<Vec<_>>()),
                elements(&field, &(10_000..10_009).collect::<Vec<_>>()),
                elements(&field, &[3]),
            ] {
                let reference = replay::replay_default(&trace, &field, &points);
                for block in [1usize, 7, 4096, usize::MAX] {
                    let lane = AnyLane::new(&trace, &field, &points, Words::Wide).map(|mut lane| {
                        run_blocks(&mut lane, &trace.ops, block.min(trace.ops.len()));
                        lane
                    });
                    let got = lane.and_then(AnyLane::finish);
                    outcomes.insert(same(&got, &reference));
                }
            }
        }
        assert!(outcomes.contains("ok with bad points"), "{outcomes:?}");
    }

    /// Option C: the 31-bit lane equals the Zp64 replay of the same 31-bit
    /// prime bit for bit, on every kernel path the machine has, for primes
    /// near 2³⁰ and just below 2³¹, with bad points and a Cancel.
    #[test]
    fn a_narrow_lane_equals_the_zp64_replay_of_the_same_prime_on_every_path() {
        let primes = [1_073_741_827u64, 2_147_483_647, 2_147_483_629, 1_000_000_007];
        let paths: Vec<Path> = [Path::Scalar, Path::Montgomery, Path::Avx2, Path::Avx512]
            .into_iter()
            .collect();
        let mut outcomes = std::collections::BTreeSet::new();
        for (case, &prime) in primes.iter().enumerate() {
            let field = Zp64::new(prime);
            let trace = random_trace(7 + case as u64, 650 + 97 * case, prime);
            for points in [
                elements(&field, &(2..35).collect::<Vec<_>>()),
                elements(&field, &(prime - 40..prime - 23).collect::<Vec<_>>()),
                elements(&field, &[5]),
            ] {
                let reference = replay::replay_default(&trace, &field, &points);
                for &path in &paths {
                    let got = AnyLane::narrow(&trace, &field, &points, path).and_then(|mut lane| {
                        run_blocks(&mut lane, &trace.ops, 333);
                        lane.finish()
                    });
                    outcomes.insert(same(&got, &reference));
                }
            }
        }
        assert!(outcomes.contains("ok with bad points"), "{outcomes:?}");
        assert!(outcomes.contains("ok"), "{outcomes:?}");
    }

    /// Option A: lockstep lanes over one shared ring (2 or 3 slots, blocks
    /// of 1 op up to the whole trace), mixed primes (62-bit and, under the
    /// 31-bit mode, 31-bit ones) and widths, equal the default replay of
    /// each job bit for bit; a job whose prime divides a constant's
    /// denominator is BadPrime alone, the others finish.
    #[test]
    fn lockstep_lanes_equal_independent_replays() {
        let wide = Zp64::new(4611686018427388039);
        let narrow = Zp64::new(2_147_483_629);
        let trace = random_trace(31, 900, wide.get_prime());
        let seven = Zp64::new(7);
        let owned = vec![
            (wide.clone(), elements(&wide, &(2..19).collect::<Vec<_>>())),
            (wide.clone(), elements(&wide, &(50_000..50_008).collect::<Vec<_>>())),
            (narrow.clone(), elements(&narrow, &(3..20).collect::<Vec<_>>())),
            // the prime 7 divides the denominator of the constant -5/7
            (seven.clone(), elements(&seven, &[1])),
            (wide.clone(), elements(&wide, &[9])),
        ];
        let jobs: Vec<(&Zp64, &[Fe])> = owned.iter().map(|(f, p)| (f, &p[..])).collect();
        let references: Vec<_> = jobs
            .iter()
            .map(|&(field, points)| replay::replay_default(&trace, field, points))
            .collect();
        assert!(matches!(references[3], Err(ReplayError::BadPrime)));
        let budget = ResourceBudget::capture_current();
        for words in [Words::Wide, Words::Narrow] {
            for (block, slots) in [(1usize, 2usize), (5, 3), (64, 2), (1 << 20, 4)] {
                let results =
                    replay_lockstep_with(&trace, &jobs, &budget, OpsIo::Mmap, block, slots, words);
                for ((got, _), reference) in results.iter().zip(&references) {
                    same(got, reference);
                }
            }
        }
        // the switch: under RUSTRED_REPLAY_U32=all the 31-bit job runs on
        // 31-bit words, still equal
        U32_TEST.with(|m| m.set(Some(U32Mode::All)));
        assert!(narrow_kernel(&narrow).is_some() && narrow_kernel(&wide).is_none());
        let results = replay_lockstep(&trace, &jobs, &budget);
        U32_TEST.with(|m| m.set(None));
        for ((got, _), reference) in results.iter().zip(&references) {
            same(got, reference);
        }
    }

    /// A lane stopped by a refused checkpoint stops the whole wave: every
    /// lane returns a stop, none hangs.
    #[test]
    fn a_refused_checkpoint_stops_every_lane_of_the_wave() {
        use crate::reduction::stopping::Stopping;
        let field = Zp64::new(4611686018427388039);
        let trace = random_trace(77, 3000, field.get_prime());
        let owned: Vec<Vec<Fe>> = (0..3)
            .map(|k| elements(&field, &(100 * k + 2..100 * k + 6).collect::<Vec<_>>()))
            .collect();
        let jobs: Vec<(&Zp64, &[Fe])> = owned.iter().map(|p| (&field, &p[..])).collect();
        let stopping = Stopping::armed(Some(5));
        let results = stopping.run(|| {
            let budget = ResourceBudget::capture_current();
            replay_lockstep_with(&trace, &jobs, &budget, OpsIo::Mmap, 64, 2, Words::Wide)
        });
        assert_eq!(results.len(), 3);
        for (result, _) in &results {
            assert!(matches!(result, Err(ReplayError::Stopped(_))));
        }
    }

    /// Option C mutant control: a 31-bit kernel whose conversion out of the
    /// 31-bit form is corrupted gives other values than the Zp64 replay
    /// (the bit-identity tests refuse it).
    #[test]
    fn the_u32_mutant_is_refused_by_the_bit_identity_check() {
        let field = Zp64::new(2_147_483_629);
        let trace = random_trace(5, 700, field.get_prime());
        let points = elements(&field, &(1000..1017).collect::<Vec<_>>());
        let reference = replay::replay_default(&trace, &field, &points).ok().expect("a clean replay");
        let kernel = Kernel32::with_path(field.get_prime(), Path::Montgomery)
            .expect("a 31-bit prime")
            .mutated(true);
        let mut lane = Lane::new(&trace, &field, Arith32 { kernel }, &points, "mutant").ok().expect("a lane");
        lane.run(&trace.ops).ok().expect("runs");
        let got = lane.finish().ok().expect("finishes");
        assert_ne!(got.values, reference.values, "the mutant must change the values");
        assert_eq!(got.good, reference.good);
    }
}
