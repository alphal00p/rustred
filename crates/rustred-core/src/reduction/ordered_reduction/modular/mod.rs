//! Finite-field weight backends for the Ordered scheduler.
//!
//! Both modular arithmetics run the scheduler once with [`ModularRecorder`]
//! as its weight arithmetic. The recorder carries `PROBES` values of every
//! weight modulo one probe prime, which are used only for the exact-zero
//! erasure decision, and records a straight-line trace of the weight
//! propagation:
//!
//! - `Init(slot, c)`: a frontier slot starts at an input coefficient;
//! - `Pop(slot)`: the popped key's weight becomes the active weight;
//! - `New/Add(slot, c)`: `slot (=|+=) active * c` for a child;
//! - `Cancel(slot)`: the merged weight of `slot` was decided to be zero and
//!   the key was erased (every evaluation verifies that it is zero);
//! - `TermNew/TermAdd/TermCancel(t, c)`: the same for terminal outputs.
//!
//! Coefficients `c` are the exact step coefficients produced by the adapters,
//! interned by value and validated against the request's context and limits
//! once per distinct value, when first interned. The trace is then evaluated
//! modulo 64-bit primes, and the per-prime images are lifted over Q by the
//! driver shared by both arithmetics (`lift.rs`):
//!
//! - `ModularSampled` replays it at sample points and interpolates every
//!   terminal per prime (`sampled.rs`, `replay.rs`);
//! - `ModularPolynomial` replays it with weights in `Z_p(d)`, several primes
//!   per replay (`polynomial/`);
//! - `Tadic` (helper-vh2) replays it with truncated Laurent series in
//!   `d - d0` over `F_p` and returns the series, never lifted (`tadic.rs`).
//!
//! All parallel work runs on the request's executor (`executor.rs`): inline
//! for one thread, else a private pool.
mod compose;
mod dense_table;
mod executor;
#[cfg(test)]
pub(crate) use executor::pools_built_on_this_thread;
mod entries;
/// reg480: `RUSTRED_DICTIONARY_SPILL_BYTES`'s grammar, for the request-start
/// check (`switches.rs`).
pub(super) use entries::parse_spill_threshold;
mod field;
mod lane;
mod lift;
mod numerator;
mod polynomial;
mod reorder;
mod replay;
mod sampled;
/// Tests: the sampled first round's width per thread (review G3).
#[cfg(test)]
pub(crate) use sampled::FIRST_TEST as SAMPLED_FIRST_TEST;
/// Tests: the sampled replay's stop-after hook per thread (batch 6).
#[cfg(test)]
pub(crate) use sampled::STOP_AFTER_TEST as SAMPLED_STOP_AFTER_TEST;
/// Tests: the sampled shard setting per thread.
#[cfg(test)]
pub(crate) use sampled::{SHARD_TEST as SAMPLED_SHARD_TEST, Shard as SampledShard};
/// A request's start under `RUSTRED_SAMPLED_SHARD` (refusals before any walk).
pub(crate) use sampled::shard_start as sampled_shard_start;
mod shared_spill;
mod simd;
mod spill;
pub(crate) use spill::ops_io;
pub(super) mod tadic;
mod window;
pub(crate) use window::CACHE_FILE as WINDOW_CACHE_FILE;

use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hasher};
use std::time::Instant;

use hashbrown::HashTable;
use rand::{Rng, SeedableRng, rngs::StdRng};
use symbolica::domains::finite_field::{FiniteFieldCore, PrimeIteratorU64, Zp64};
use symbolica::domains::{Field, Ring, RingOps};
use symbolica::prelude::Integer;

use self::dense_table::DenseTable;
use self::executor::Executor;
use self::field::{DenseRational, Fe, reduce};
use self::polynomial::{Basis, BasisBuilder, PolynomialSource};
use self::sampled::SampledSource;
use super::OrderedWeights;
use super::arithmetic::{
    ModularCommon, OrderedWeightArithmetic, PolynomialOptions, SampledOptions, TadicOptions,
};
use super::composition::{ComposedTerminals, OrderedTerminalComposer};
use crate::algebra::{Coefficient, CoefficientContext, ExactAlgebraLimits};
use crate::family::IntegralKey;
use crate::reduction::{ReductionError, ReductionLimits};

/// Probe values per weight used only for zero decisions in the recording pass.
pub(super) const PROBES: usize = 2;

/// Interned coefficients converted to dense form between two resource
/// checkpoints when a recording finishes.
const FINISH_CHECKPOINT_ENTRIES: usize = 1024;

pub(crate) fn error(detail: impl Into<String>) -> ReductionError {
    ReductionError::ModularWeights {
        detail: detail.into(),
    }
}

/// The modular arithmetics interpolate in at most one variable.
pub(super) fn check_context(context: &CoefficientContext) -> Result<(), ReductionError> {
    if context.variables().len() > 1 {
        return Err(error(
            "modular Ordered weights require a coefficient context with at most one variable",
        ));
    }
    Ok(())
}

/// prof-j11: the factor-basis size above which a `ModularPolynomial` lift
/// replays as `ModularSampled`: `RUSTRED_MODULAR_POLY_SAMPLED_ABOVE=n`
/// (default [`POLY_SAMPLED_ABOVE`]; `off` or `0`: never).
pub(crate) fn polynomial_sampled_above() -> Option<usize> {
    if let Some(above) = test_sampled_above() {
        return above;
    }
    static ABOVE: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *ABOVE.get_or_init(|| {
        parse_sampled_above(
            std::env::var("RUSTRED_MODULAR_POLY_SAMPLED_ABOVE")
                .ok()
                .as_deref(),
        )
    })
}

/// Default of [`polynomial_sampled_above`]: measured break-even between 102
/// (4L top cells, polynomial faster) and 131 factors (sampled 1.10x faster).
pub(crate) const POLY_SAMPLED_ABOVE: usize = 128;

/// The value of `RUSTRED_MODULAR_POLY_SAMPLED_ABOVE`: unset or unparsable ->
/// the default; `off` / `0` -> never; `n` -> above `n` factors.
pub(crate) fn parse_sampled_above(value: Option<&str>) -> Option<usize> {
    match value.map(str::trim) {
        None => Some(POLY_SAMPLED_ABOVE),
        Some("off" | "0") => None,
        Some(text) => Some(text.parse::<usize>().unwrap_or(POLY_SAMPLED_ABOVE)),
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: `Some(threshold)` replaces [`polynomial_sampled_above`] on this thread.
    pub(crate) static TEST_SAMPLED_ABOVE: std::cell::Cell<Option<Option<usize>>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn test_sampled_above() -> Option<Option<usize>> {
    TEST_SAMPLED_ABOVE.with(std::cell::Cell::get)
}

#[cfg(not(test))]
fn test_sampled_above() -> Option<Option<usize>> {
    None
}

/// How the recorded trace is evaluated modulo each prime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lifter {
    /// Replays at sample points and per-prime interpolation.
    Sampled(SampledOptions),
    /// Replays over `Z_p(d)`.
    Polynomial(PolynomialOptions),
    /// helper-vh2: series replays at `d0`, never lifted.
    Tadic(TadicOptions),
}

impl Lifter {
    /// The common options and evaluation of a modular arithmetic.
    pub(crate) fn of(arithmetic: OrderedWeightArithmetic) -> Option<(ModularCommon, Self)> {
        match arithmetic {
            OrderedWeightArithmetic::Exact => None,
            OrderedWeightArithmetic::ModularSampled(common, sampled) => {
                Some((common, Self::Sampled(sampled)))
            }
            OrderedWeightArithmetic::ModularPolynomial(common, polynomial) => {
                Some((common, Self::Polynomial(polynomial)))
            }
            OrderedWeightArithmetic::Tadic(common, tadic) => Some((common, Self::Tadic(tadic))),
        }
    }

    fn validate(&self) -> Result<(), String> {
        match self {
            Self::Sampled(options) => options.validate(),
            Self::Polynomial(options) => options.validate(),
            Self::Tadic(options) => options.validate(),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Sampled(_) => "modular_sampled",
            Self::Polynomial(_) => "modular_polynomial",
            Self::Tadic(_) => "tadic",
        }
    }
}

/// rr-par: the hash the recorder interns `coefficient` under, so that the
/// workers can compute it ahead of the sequential merge (`Pipelined`).
pub(crate) fn coefficient_hash(coefficient: &Coefficient) -> u64 {
    FxBuild.hash_one(coefficient)
}

/// Interned coefficient reference; the top bit marks a constant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub(super) struct CoefRef(u32);

const CONSTANT_FLAG: u32 = 1 << 31;

impl CoefRef {
    #[inline(always)]
    pub fn is_constant(self) -> bool {
        self.0 & CONSTANT_FLAG != 0
    }
    #[inline(always)]
    pub fn index(self) -> usize {
        (self.0 & !CONSTANT_FLAG) as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum OpTag {
    Init = 0,
    Pop = 1,
    New = 2,
    Add = 3,
    Cancel = 4,
    TermNew = 5,
    TermAdd = 6,
    TermCancel = 7,
}

/// walk1 (W1 a): the slot of an op is split. Its low `SLOT_BITS` bits sit
/// in the op word under the 3-bit tag; its next `SLOT_HIGH_BITS` bits sit
/// in bits 28-30 of the coefficient word (`SLOT_HIGH_SHIFT`), which a
/// coefficient reference never uses: indices stay below
/// [`COEFFICIENT_INDEX_LIMIT`] (2^28) and the constant flag is bit 31. A
/// slot below 2^`SLOT_BITS` leaves those bits zero, so every op, trace and
/// digest of such a walk is byte-identical to the 29-bit encoding; the
/// live-slot limit grows from 2^29 to 2^32 - 1 ([`SLOT_LIMIT`]) at no trace
/// cost. Unit tests lower the split to 12 bits (limit 2^15) and the
/// test-only feature `slot-split-test` (a CLI for crossing rows) to 18 bits
/// (boundary 262,144, limit 2^21 = 2,097,152: an sC walk, 1.2 M peak
/// slots, crosses it), so that small walks run the high-bit path; the codec
/// is also tested at the production split ([`op_codec`]).
#[cfg(test)]
const SLOT_BITS: u32 = 12;
#[cfg(all(not(test), feature = "slot-split-test"))]
const SLOT_BITS: u32 = 18;
#[cfg(all(not(test), not(feature = "slot-split-test")))]
const SLOT_BITS: u32 = 29;
/// The split of this build (29 in production): the resume request
/// directory of a `slot-split-test` build carries it (batch-3 review W-N5).
// walk1 (batch-5 WK-6): read only by a non-test build with the feature.
#[cfg_attr(any(test, not(feature = "slot-split-test")), allow(dead_code))]
pub(crate) const SLOT_SPLIT_BITS: u32 = SLOT_BITS;
const SLOT_MASK: u32 = (1 << SLOT_BITS) - 1;
const SLOT_HIGH_BITS: u32 = 3;
const SLOT_HIGH_SHIFT: u32 = 28;
const SLOT_HIGH_MASK: u32 = ((1 << SLOT_HIGH_BITS) - 1) << SLOT_HIGH_SHIFT;
/// walk1 (W1 a): live frontier slots (and terminal accumulators) are
/// numbered below this bound; allocation at the bound fails with a typed
/// error, never wraps.
const SLOT_LIMIT: u32 = op_codec::slot_limit(SLOT_BITS);
/// walk1 (W1 a): the number of distinct constant (and, separately,
/// polynomial) coefficient references; interning one more fails with a typed
/// error (bits 28-30 of a reference belong to the slot).
const COEFFICIENT_INDEX_LIMIT: u32 = 1 << SLOT_HIGH_SHIFT;
/// walk1 (W1 a): the largest slot the layered mode (`RUSTRED_ORDERED_LAYERED`)
/// may use: its ops hold a raw shared-table id in the whole coefficient word
/// until `ModularRecorder::layered_map_refs` numbers it, so it keeps the
/// 29-bit (low-field) limit.
pub(super) const LAYERED_SLOT_LIMIT: u32 = SLOT_MASK;

/// walk1 (W1 a): the split slot codec as functions of the split point, so a
/// unit test can run it at a lowered split without the feature.
pub(super) mod op_codec {
    use super::{SLOT_HIGH_BITS, SLOT_HIGH_MASK, SLOT_HIGH_SHIFT};

    /// The number of slots the split at `low` bits can address, capped at
    /// `u32::MAX` (slot `u32::MAX` itself is never handed out).
    pub(crate) const fn slot_limit(low: u32) -> u32 {
        if low + SLOT_HIGH_BITS >= 32 {
            u32::MAX
        } else {
            1 << (low + SLOT_HIGH_BITS)
        }
    }

    /// `(word, coefficient word)` of an op.
    #[inline(always)]
    pub(crate) fn encode(low: u32, tag: u32, slot: u32, coefficient: u32) -> (u32, u32) {
        assert!(
            coefficient & SLOT_HIGH_MASK == 0,
            "coefficient reference {coefficient:#x} reaches into the slot bits"
        );
        assert!(slot < slot_limit(low), "slot {slot} beyond the op encoding");
        let mask = (1_u32 << low) - 1;
        (
            (tag << low) | (slot & mask),
            coefficient | ((slot >> low) << SLOT_HIGH_SHIFT),
        )
    }

    /// The slot of `(word, coefficient word)`.
    #[inline(always)]
    pub(crate) fn slot(low: u32, word: u32, coefficient: u32) -> u32 {
        let mask = (1_u32 << low) - 1;
        (word & mask) | (((coefficient & SLOT_HIGH_MASK) >> SLOT_HIGH_SHIFT) << low)
    }

    /// The coefficient reference bits of a coefficient word.
    #[inline(always)]
    pub(crate) fn coefficient(coefficient: u32) -> u32 {
        coefficient & !SLOT_HIGH_MASK
    }
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(super) struct Op {
    word: u32,
    /// The coefficient reference, with the slot's high bits in bits 28-30
    /// (walk1 W1 a): read it with [`Op::coefficient`], write it with
    /// [`Op::set_coefficient`].
    coefficient_word: u32,
}

impl Op {
    /// fwd-opt: an op of the layered mode whose coefficient is still a raw
    /// shared-table id (`ModularRecorder::layered_map_refs` numbers it). The
    /// raw id fills the whole coefficient word, so the slot must fit the low
    /// field ([`LAYERED_SLOT_LIMIT`]; the layered frontier refuses beyond).
    pub(super) fn layered(tag: OpTag, slot: u32, raw: u32) -> Self {
        assert!(
            slot <= LAYERED_SLOT_LIMIT,
            "layered slot {slot} beyond the 29-bit field"
        );
        Self {
            word: ((tag as u32) << SLOT_BITS) | slot,
            coefficient_word: raw,
        }
    }

    /// fwd-opt: an op without a coefficient (`Pop`, `Cancel`, `TermCancel`).
    pub(super) fn bare(tag: OpTag, slot: u32) -> Self {
        Self::new(tag, slot, CoefRef(CONSTANT_FLAG))
    }

    fn new(tag: OpTag, slot: u32, coefficient: CoefRef) -> Self {
        let (word, coefficient_word) = op_codec::encode(SLOT_BITS, tag as u32, slot, coefficient.0);
        Self {
            word,
            coefficient_word,
        }
    }
    #[inline(always)]
    pub fn tag(self) -> OpTag {
        match self.word >> SLOT_BITS {
            0 => OpTag::Init,
            1 => OpTag::Pop,
            2 => OpTag::New,
            3 => OpTag::Add,
            4 => OpTag::Cancel,
            5 => OpTag::TermNew,
            6 => OpTag::TermAdd,
            _ => OpTag::TermCancel,
        }
    }
    #[inline(always)]
    pub fn slot(self) -> usize {
        op_codec::slot(SLOT_BITS, self.word, self.coefficient_word) as usize
    }
    /// The coefficient reference (without the slot's high bits).
    #[inline(always)]
    pub fn coefficient(self) -> CoefRef {
        CoefRef(op_codec::coefficient(self.coefficient_word))
    }
    /// Replace the coefficient reference, keeping the slot's high bits.
    #[inline(always)]
    pub fn set_coefficient(&mut self, coefficient: CoefRef) {
        assert!(
            coefficient.0 & SLOT_HIGH_MASK == 0,
            "coefficient reference {:#x} reaches into the slot bits",
            coefficient.0
        );
        self.coefficient_word = coefficient.0 | (self.coefficient_word & SLOT_HIGH_MASK);
    }
    /// fwd-opt (layered mode): the raw shared-table id an op of
    /// [`Op::layered`] holds before its reference is numbered.
    pub(super) fn layered_raw(self) -> u32 {
        self.coefficient_word
    }
    /// fwd-opt (layered mode): number the raw id ([`Op::layered_raw`]); the
    /// slot fits the low field, so the whole word is the reference.
    pub(super) fn bind_layered(&mut self, coefficient: CoefRef) {
        assert!(
            coefficient.0 & SLOT_HIGH_MASK == 0,
            "coefficient reference {:#x} reaches into the slot bits",
            coefficient.0
        );
        self.coefficient_word = coefficient.0;
    }
    /// The two words as stored (digests, serialisation): byte-identical to
    /// the 29-bit encoding for every slot below 2^29.
    #[inline(always)]
    pub(super) fn raw(self) -> (u32, u32) {
        (self.word, self.coefficient_word)
    }
}

/// walk1 (W1 a): the typed error of a coefficient reference count that
/// reached [`COEFFICIENT_INDEX_LIMIT`].
/// walk1 (W1 a): a count or number read from a resume state, refused (typed
/// error, never truncated) above `max`.
fn resume_u32(value: u64, max: u32, what: &str) -> Result<u32, String> {
    u32::try_from(value)
        .ok()
        .filter(|&v| v <= max)
        .ok_or_else(|| {
            format!("{what}: {value} is above this binary's limit {max} (not continued)")
        })
}

/// walk1 (W1 a): a coefficient reference read from a resume state. A state
/// of an older encoding with an index at or above 2^28 would put bits into
/// the slot field: it is refused.
fn resume_reference(value: u64) -> Result<u32, String> {
    u32::try_from(value)
        .ok()
        .filter(|&v| v & SLOT_HIGH_MASK == 0)
        .ok_or_else(|| {
            format!("coefficient reference {value:#x} at or above 2^28 in its kind (an older encoding): not continued")
        })
}

fn coefficient_limit_error(kind: &str) -> ReductionError {
    error(format!(
        "too many distinct {kind} coefficients (at most 2^28 per kind: bits 28-30 of a reference hold the slot)"
    ))
}

fn statistics_requested() -> bool {
    std::env::var_os("RUSTRED_ORDERED_MODULAR_STATS").is_some()
}

/// replay-io-simd-u32 (2026-12-13): the statistics' trace digest, and the
/// `recorded` stage line and coefficient-table profile reported with it, cost
/// one single-threaded SipHash pass over every op and two over the whole
/// coefficient table before the replay (about 110 s of every T271n19 restart:
/// 2.0e9 ops, 9.8e6 polynomials). `RUSTRED_ORDERED_MODULAR_STATS_DIGEST=0`
/// (or `off`, `false`) keeps the statistics line and skips them
/// (`trace_digest` null); unset or on: unchanged.
fn statistics_digest() -> bool {
    statistics_requested()
        && !matches!(
            std::env::var("RUSTRED_ORDERED_MODULAR_STATS_DIGEST").as_deref().map(str::trim),
            Ok("0" | "off" | "false")
        )
}

/// EN-3 (batch 5): the CPU clock a replay job is timed with
/// (`replay_cpu_seconds`, `composition_cpu_seconds`,
/// `replay_phase_cpu_seconds`): its own thread's for a job that runs on one
/// thread (a sampled batch, a t-adic prime, a polynomial job without the
/// pool), the whole process's for a polynomial job spread over the pool (the
/// jobs then run one at a time). Before batch 5 these figures were sums of
/// the jobs' wall times, which overstate CPU on a loaded node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CpuClock {
    Thread,
    Process,
}

impl CpuClock {
    /// The CPU seconds of this clock so far (0 when the clock is refused).
    pub(super) fn seconds(self) -> f64 {
        let id = match self {
            CpuClock::Thread => libc::CLOCK_THREAD_CPUTIME_ID,
            CpuClock::Process => libc::CLOCK_PROCESS_CPUTIME_ID,
        };
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime writes only the timespec it is given.
        if unsafe { libc::clock_gettime(id, &mut now) } != 0 {
            return 0.0;
        }
        now.tv_sec as f64 + now.tv_nsec as f64 * 1e-9
    }
}

impl Trace {
    fn digest(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash};
        let mut hasher = DefaultHasher::new();
        for op in &self.ops {
            op.raw().hash(&mut hasher);
        }
        self.constants.hash(&mut hasher);
        for index in 0..self.polynomials.len() {
            let polynomial = self.polynomials.dense(index);
            (&polynomial.numerator, &polynomial.denominator).hash(&mut hasher);
        }
        (self.slots, self.terminal_slots).hash(&mut hasher);
        hasher.finish()
    }
}

impl Trace {
    /// helper-vh2: the slot discipline on which the replays agree. The
    /// sampled replay COPIES a slot on `Pop` and leaves an erased slot as it
    /// was; the polynomial and t-adic replays TAKE it (empty = exact zero).
    /// They agree iff no slot is read (`Add`, `Pop`, `Cancel`; terminals:
    /// `TermAdd`, `TermCancel`, or being an output) after its `Pop`/erasure
    /// and before a `New`/`Init` (`TermNew`) overwrites it. A slot never
    /// written reads as zero in every replay. Returns the first violation.
    pub(super) fn slot_discipline(&self, outputs: &[usize]) -> Result<(), String> {
        // 0 = never written, 1 = live, 2 = taken (popped or erased).
        let mut weights = vec![0u8; self.slots];
        let mut terminals = vec![0u8; self.terminal_slots];
        for (index, op) in self.ops.iter().enumerate() {
            let slot = op.slot();
            let tag = op.tag();
            let state = match tag {
                OpTag::TermNew | OpTag::TermAdd | OpTag::TermCancel => terminals.get_mut(slot),
                _ => weights.get_mut(slot),
            }
            .ok_or_else(|| format!("op {index} ({tag:?}) names slot {slot} beyond the trace"))?;
            match tag {
                OpTag::Init | OpTag::New | OpTag::TermNew => *state = 1,
                OpTag::Add | OpTag::TermAdd => {
                    if *state == 2 {
                        return Err(format!(
                            "op {index} ({tag:?}) accumulates into slot {slot} after its pop/erasure"
                        ));
                    }
                    *state = 1;
                }
                OpTag::Pop | OpTag::Cancel | OpTag::TermCancel => {
                    if *state == 2 {
                        return Err(format!(
                            "op {index} ({tag:?}) reads slot {slot} after its pop/erasure"
                        ));
                    }
                    *state = 2;
                }
            }
        }
        for &slot in outputs {
            if terminals.get(slot) == Some(&2) {
                return Err(format!("output terminal {slot} was erased before the end"));
            }
        }
        Ok(())
    }

    /// rr-par diagnostics: the dataflow structure of the trace. A step is a
    /// `Pop` with the products that follow it; it can run once every write
    /// (`Init`, `New`, `Add`) into the popped value has run. Reports the
    /// number of steps, the number of dependency levels, the critical path
    /// in operations (each operation costs 1) and the total operations, so
    /// the parallelism available to a replay pass is `ops / critical`.
    fn dataflow_profile(&self) -> String {
        // Per slot: (level, finish time in ops) of the value it holds.
        let mut slot_state = vec![(0u32, 0u64); self.slots];
        let mut terminal_finish = vec![0u64; self.terminal_slots];
        let (mut steps, mut levels, mut critical) = (0u64, 0u32, 0u64);
        let (mut level, mut start, mut clock) = (0u32, 0u64, 0u64);
        let mut histogram: std::collections::BTreeMap<u32, u64> = Default::default();
        let mut step_ops = 0u64;
        let flush = |level: u32, ops: u64, histogram: &mut std::collections::BTreeMap<u32, u64>| {
            if ops > 0 {
                *histogram.entry(level).or_default() += 1;
            }
        };
        for op in &self.ops {
            let slot = op.slot();
            match op.tag() {
                OpTag::Init => slot_state[slot] = (0, 1),
                OpTag::Pop => {
                    flush(level, step_ops, &mut histogram);
                    steps += 1;
                    step_ops = 0;
                    let (value_level, ready) = slot_state[slot];
                    level = value_level + 1;
                    levels = levels.max(level);
                    start = ready;
                    clock = start;
                    slot_state[slot] = (0, 0);
                }
                OpTag::New => {
                    clock += 1;
                    step_ops += 1;
                    slot_state[slot] = (level, clock);
                }
                OpTag::Add => {
                    clock += 1;
                    step_ops += 1;
                    let state = &mut slot_state[slot];
                    *state = (state.0.max(level), state.1.max(clock));
                }
                OpTag::Cancel => slot_state[slot] = (0, 0),
                OpTag::TermNew | OpTag::TermAdd => {
                    clock += 1;
                    step_ops += 1;
                    terminal_finish[slot] = terminal_finish[slot].max(clock);
                }
                OpTag::TermCancel => {}
            }
            critical = critical.max(clock);
        }
        flush(level, step_ops, &mut histogram);
        let _ = start;
        // Width per level: steps at that level; summarize by deciles.
        let widths: Vec<u64> = histogram.values().copied().collect();
        let max_width = widths.iter().copied().max().unwrap_or(0);
        let narrow = widths.iter().filter(|&&w| w < 16).count();
        format!(
            "{{\"stage\":\"dataflow\",\"ops\":{},\"steps\":{steps},\"levels\":{levels},\
             \"critical_ops\":{critical},\"parallelism\":{:.2},\"max_level_width\":{max_width},\
             \"levels_narrower_than_16\":{narrow}}}",
            self.ops.len(),
            self.ops.len() as f64 / critical.max(1) as f64,
        )
    }
}

/// The weight-independent numeric program of one Ordered request.
pub(super) struct Trace {
    ops: spill::OpStore,
    /// Rational constants `(numerator, denominator)`.
    constants: Vec<(Integer, Integer)>,
    /// Non-constant univariate rational functions.
    polynomials: DenseTable,
    /// Peak number of simultaneously live frontier slots.
    slots: usize,
    /// Terminal accumulators (including cancelled ones).
    terminal_slots: usize,
    /// `(phase, index of its first op)` at every phase start, in order
    /// (diagnostics only; not part of the digest).
    phase_starts: Vec<(usize, usize)>,
    /// memlow2 (A): the rows of the sampled replay's windowed coefficient
    /// table, planned at its first replay (not part of the digest). The ops
    /// are not changed after that: the t-adic arithmetic re-points only the
    /// Init ops, from one constant to another (`tadic.rs`).
    window: std::sync::OnceLock<window::Window>,
}

impl Trace {
    /// memlow2 (A): the windowed coefficient table's plan (made once).
    fn window(&self) -> &window::Window {
        self.window.get_or_init(|| {
            let started = Instant::now();
            // replay-io-simd-u32 (Option D): the window cache of a resume
            // trace (`RUSTRED_RESUME_WINDOW_CACHE=1`), else the plan.
            let (window, source) = window::Window::plan_cached(self);
            // Option B: the planning pass leaves no trace pages behind
            // (`RUSTRED_REPLAY_OPS_IO` other than mmap).
            self.ops.release_all();
            if replay::progress_enabled() {
                eprintln!(
                    "rustred replay: coefficient window: {} polynomials ({} referenced), {} rows \
                     (chunks of {}), {source} in {:.1} s",
                    self.polynomials.len(),
                    window.referenced(),
                    window.row_count(),
                    window::CHUNK,
                    started.elapsed().as_secs_f64()
                );
            }
            window
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ModularWeight {
    slot: u32,
    probe: [Fe; PROBES],
}

pub(crate) struct ModularContribution {
    coefficient: CoefRef,
    probe: [Fe; PROBES],
    zero: bool,
}

#[derive(Default, Clone, Copy)]
struct FxBuild;

struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }
    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.write_u64(value as u64);
    }
    #[inline]
    fn write_u16(&mut self, value: u16) {
        self.write_u64(value as u64);
    }
    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.write_u64(value as u64);
    }
    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
    #[inline]
    fn write_i64(&mut self, value: i64) {
        self.write_u64(value as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

impl BuildHasher for FxBuild {
    type Hasher = FxHasher;
    fn build_hasher(&self) -> FxHasher {
        FxHasher(0)
    }
}

/// Statistics of one modular request (recording plus reconstruction).
///
/// The recording counters, the consumed primes and the degrees and sizes of
/// the result are independent of the number of threads; the timings, the
/// rounds, the work computed ahead of need (`discarded_images` and the replay
/// counters of the images behind them) and the thread counts are not.
#[derive(Clone, Debug, Default)]
pub(crate) struct ModularStatistics {
    pub arithmetic: &'static str,
    pub ops: usize,
    pub constants: usize,
    pub polynomials: usize,
    pub peak_slots: usize,
    pub terminal_slots: usize,
    pub output_terminals: usize,
    pub coefficient_lookups: usize,
    pub record_seconds: f64,
    pub prepare_seconds: f64,
    pub replay_seconds: f64,
    /// EN-3: the CPU seconds of the replay jobs, summed over jobs (thread CPU
    /// of a job on one thread, process CPU of a polynomial job spread over
    /// the pool; [`CpuClock`]).
    pub replay_cpu_seconds: f64,
    pub interpolation_seconds: f64,
    pub lift_seconds: f64,
    /// Requested worker threads, threads of the private pool (0 = inline),
    /// distinct threads that ran jobs, and whether all jobs ran on the caller.
    pub threads: usize,
    pub pool_threads: usize,
    pub job_threads: usize,
    pub jobs_on_caller_only: bool,
    /// Image rounds requested from the image source.
    pub rounds: usize,
    pub batches: usize,
    /// Sample points replayed (reconstruction and verification).
    pub points_replayed: usize,
    /// Usable reconstruction images consumed by the lift.
    pub primes: usize,
    /// Fresh verification primes consumed.
    pub verification_primes: usize,
    /// Primes the image source could not use.
    pub unusable_primes: usize,
    /// Images computed ahead of need and never consumed.
    pub discarded_images: usize,
    pub points_first_prime: usize,
    pub points_per_prime: usize,
    /// memlow3 (`ModularSampled`): bytes of one replay point
    /// (`replay::point_bytes`), the bound on the points in flight (0: none)
    /// and the most points the batches running together held.
    pub replay_point_bytes: usize,
    pub replay_points_bound: usize,
    pub replay_points_in_flight: usize,
    pub max_numerator_degree: usize,
    pub max_denominator_degree: usize,
    pub max_coefficient_bits: usize,
    /// Consumed images outside the winning signature group.
    pub unlucky_images: usize,
    /// Points dropped as poles: of a step coefficient (`ModularSampled`), of a
    /// composition coefficient, or of a terminal image at a composition point
    /// (`ModularPolynomial`).
    pub bad_points: usize,
    pub verification_failures: usize,
    pub cancel_checks: usize,
    /// `ModularPolynomial`: factor basis of the step-coefficient denominators
    /// (all, linear) and the time to factor them. A lift that switched to
    /// sampled stops factoring once the count passes the threshold: then the
    /// factors found up to that point.
    pub basis_factors: usize,
    pub basis_linear_factors: usize,
    pub factor_seconds: f64,
    /// `ModularPolynomial`: replay jobs, primes they replayed, and the
    /// largest resident weight storage of one job (field elements; counted
    /// only when statistics are reported, else 0).
    pub passes: usize,
    pub lanes_replayed: usize,
    pub peak_weight_words: usize,
    /// `ModularPolynomial`: replay CPU seconds per scheduler phase (summed
    /// over jobs; phase `None` = input admission before the first phase):
    /// the thread CPU of each job run on one thread (EN-3); a job spread
    /// over the pool adds nothing here.
    pub replay_phase_cpu_seconds: Vec<(Option<usize>, f64)>,
    /// `ModularPolynomial`: per phase, the field elements (per lane) of the
    /// active weight summed over its products: the replay's op volume.
    pub replay_phase_volume: Vec<(Option<usize>, f64)>,
    /// Digest of the recorded trace (ops with their slots and coefficient
    /// references, and the coefficient tables in interning order), computed
    /// only when statistics are reported. Equal digests mean identical
    /// replays.
    pub trace_digest: Option<u64>,
    /// Terminal composition (compose before lift): whether it ran, its
    /// outputs (the lifted coefficients), plan entries and distinct
    /// coefficients, the CPU seconds of the per-prime composition (summed
    /// over jobs, timed as `replay_cpu_seconds`), the seconds to build the
    /// plan, and the points of the
    /// `ModularPolynomial` compositions.
    pub composed: bool,
    pub composed_outputs: usize,
    pub composition_entries: usize,
    pub composition_coefficients: usize,
    pub composition_cpu_seconds: f64,
    pub composition_plan_seconds: f64,
    pub composition_points: usize,
    /// The composed lift failed closed (a `ModularWeights` error: prime or
    /// point budget, ...) and the raw terminals were lifted instead (the
    /// caller then substitutes exactly); the wall seconds of the failed
    /// composed attempt. The other counters are those of the raw lift.
    pub composition_fallback: bool,
    pub composition_fallback_seconds: f64,
    /// helper-vh2 `Tadic`: trace operations the precision plan skipped (no
    /// output reads their value), the largest and smallest planned absolute
    /// precision, and the longest series (coefficients) of the replays.
    pub tadic_dead_ops: usize,
    pub tadic_max_need: i32,
    pub tadic_min_need: i32,
    pub tadic_max_length: usize,
    /// helper-vh2 `Tadic` certificate: recorded erasures (`Cancel` + `TermCancel` ops) of the trace, all
    /// re-checked at the check points of every prime; histogram `(valuation at d0, live product ops)` of the step
    /// coefficients the plan met (the precision losses: a valuation `-k` costs `k` orders); digest of the plan's
    /// need per operation.
    pub tadic_erasures: usize,
    pub tadic_valuation_histogram: Vec<(i32, usize)>,
    pub tadic_plan_digest: Option<u64>,
    /// helper-vh2 B3: recordings behind the replays (1: one trace for every
    /// seed and weight vector) and one JSON object per (vector, seed) replay.
    pub tadic_recordings: usize,
    pub tadic_variant_records: Vec<String>,
}

impl ModularStatistics {
    pub(crate) fn to_json(&self) -> String {
        format!(
            concat!(
                "{{\"arithmetic\":\"{}\",\"ops\":{},\"constants\":{},\"polynomials\":{},",
                "\"peak_slots\":{},\"terminal_slots\":{},\"output_terminals\":{},",
                "\"coefficient_lookups\":{},",
                "\"record_seconds\":{:.6},\"prepare_seconds\":{:.6},\"replay_seconds\":{:.6},",
                "\"replay_cpu_seconds\":{:.6},\"interpolation_seconds\":{:.6},\"lift_seconds\":{:.6},",
                "\"threads\":{},\"pool_threads\":{},\"job_threads\":{},\"jobs_on_caller_only\":{},",
                "\"rounds\":{},\"batches\":{},\"points_replayed\":{},\"primes\":{},",
                "\"verification_primes\":{},\"unusable_primes\":{},\"discarded_images\":{},",
                "\"points_first_prime\":{},\"points_per_prime\":{},",
                "\"replay_point_bytes\":{},\"replay_points_bound\":{},\"replay_points_in_flight\":{},",
                "\"max_numerator_degree\":{},\"max_denominator_degree\":{},",
                "\"max_coefficient_bits\":{},\"unlucky_images\":{},\"bad_points\":{},",
                "\"verification_failures\":{},\"cancel_checks\":{},",
                "\"basis_factors\":{},\"basis_linear_factors\":{},\"factor_seconds\":{:.6},",
                "\"passes\":{},\"lanes_replayed\":{},\"peak_weight_words\":{},\"trace_digest\":{},",
                "\"composed\":{},\"composed_outputs\":{},\"composition_entries\":{},",
                "\"composition_coefficients\":{},\"composition_cpu_seconds\":{:.6},",
                "\"composition_plan_seconds\":{:.6},\"composition_points\":{},",
                "\"composition_fallback\":{},\"composition_fallback_seconds\":{:.6},",
                "\"tadic_dead_ops\":{},\"tadic_max_need\":{},\"tadic_min_need\":{},",
                "\"tadic_max_length\":{},",
                "\"tadic_erasures\":{},\"tadic_valuation_histogram\":[{}],\"tadic_plan_digest\":{},",
                "\"tadic_recordings\":{},\"tadic_variants\":[{}],",
                "\"replay_phase_cpu_seconds\":[{}],\"replay_phase_volume\":[{}]}}"
            ),
            self.arithmetic,
            self.ops,
            self.constants,
            self.polynomials,
            self.peak_slots,
            self.terminal_slots,
            self.output_terminals,
            self.coefficient_lookups,
            self.record_seconds,
            self.prepare_seconds,
            self.replay_seconds,
            self.replay_cpu_seconds,
            self.interpolation_seconds,
            self.lift_seconds,
            self.threads,
            self.pool_threads,
            self.job_threads,
            self.jobs_on_caller_only,
            self.rounds,
            self.batches,
            self.points_replayed,
            self.primes,
            self.verification_primes,
            self.unusable_primes,
            self.discarded_images,
            self.points_first_prime,
            self.points_per_prime,
            self.replay_point_bytes,
            self.replay_points_bound,
            self.replay_points_in_flight,
            self.max_numerator_degree,
            self.max_denominator_degree,
            self.max_coefficient_bits,
            self.unlucky_images,
            self.bad_points,
            self.verification_failures,
            self.cancel_checks,
            self.basis_factors,
            self.basis_linear_factors,
            self.factor_seconds,
            self.passes,
            self.lanes_replayed,
            self.peak_weight_words,
            self.trace_digest
                .map_or("null".into(), |digest| format!("\"{digest:016x}\"")),
            self.composed,
            self.composed_outputs,
            self.composition_entries,
            self.composition_coefficients,
            self.composition_cpu_seconds,
            self.composition_plan_seconds,
            self.composition_points,
            self.composition_fallback,
            self.composition_fallback_seconds,
            self.tadic_dead_ops,
            self.tadic_max_need,
            self.tadic_min_need,
            self.tadic_max_length,
            self.tadic_erasures,
            self.tadic_valuation_histogram
                .iter()
                .map(|(valuation, ops)| format!("[{valuation},{ops}]"))
                .collect::<Vec<_>>()
                .join(","),
            self.tadic_plan_digest
                .map_or("null".into(), |digest| format!("\"{digest:016x}\"")),
            self.tadic_recordings,
            self.tadic_variant_records.join(","),
            self.replay_phase_cpu_seconds
                .iter()
                .map(|(phase, seconds)| format!(
                    "[{},{seconds:.6}]",
                    phase.map_or("null".into(), |phase| phase.to_string())
                ))
                .collect::<Vec<_>>()
                .join(","),
            self.replay_phase_volume
                .iter()
                .map(|(phase, volume)| format!(
                    "[{},{volume:.0}]",
                    phase.map_or("null".into(), |phase| phase.to_string())
                ))
                .collect::<Vec<_>>()
                .join(","),
        )
    }
}

/// Recording weight backend.
#[derive(Clone)]
pub(crate) struct ModularRecorder {
    common: ModularCommon,
    lifter: Lifter,
    context: CoefficientContext,
    limits: ExactAlgebraLimits,
    probe_field: Zp64,
    probe_points: [Fe; PROBES],
    table: HashTable<u32>,
    entries: entries::Entries,
    entry_refs: Vec<CoefRef>,
    entry_hashes: Vec<u64>,
    constant_probe: Vec<Fe>,
    polynomial_probe: Vec<[Fe; PROBES]>,
    constant_count: u32,
    polynomial_count: u32,
    ops: Vec<Op>,
    phase_starts: Vec<(usize, usize)>,
    free_slots: Vec<u32>,
    next_slot: u32,
    terminal_slots: u32,
    lookups: usize,
    started: Instant,
    /// First round of a polynomial lift (`OrderedTuning::modular_round`).
    modular_round: Option<usize>,
    /// One replay job on the whole pool (`OrderedTuning::par_replay`).
    par_replay: bool,
    /// rr-par2: the table the workers intern step coefficients into, and per
    /// shard the reference of each of its ids once the sequence reached it.
    shared: Option<std::sync::Arc<SharedIntern>>,
    shared_refs: Vec<Vec<u32>>,
    /// fwd-opt: light handles of this request -> (reference, zero).
    handles: std::collections::HashMap<u64, (CoefRef, bool), FxBuild>,
    /// vk5l-physrun channel replay: the entry index of every admitted input
    /// (each input its own unshared polynomial entry), in admission order.
    multi_inputs: Option<Vec<u32>>,
    /// vk5l-physrun level 2: the spill file of this request's ops (see
    /// `spill`); `None`: the ops stay in memory.
    spill: Option<std::sync::Arc<std::sync::Mutex<spill::Spill>>>,
    /// Channel replay: the probe values of the k-th admitted input
    /// (Σ λ_c · probe(input of channel c)), in admission order.
    multi_probes: std::collections::VecDeque<[Fe; PROBES]>,
    /// opcount1 grouped rows: `Pop` ops recorded so far (the index of the
    /// next popped step).
    guard_pops: u64,
    /// opcount1 grouped rows: `(pop index, guard index)` of every guard of
    /// every popped step, in pop order (`None`: not logged; see
    /// [`Self::set_step_guard_log`]).
    guard_log: Option<Vec<(u32, u32)>>,
    /// helper-vh2 B3: seeds and weight vectors the t-adic replay of this
    /// one recording serves (`None`: the request's seed and weights).
    tadic_variants: Option<tadic::TadicVariants>,
}

/// rr-par2: shards of [`SharedIntern`] (low bits of an id).
const INTERN_SHARD_BITS: u32 = 6;
const INTERN_SHARDS: usize = 1 << INTERN_SHARD_BITS;
/// `shared_refs` entry of an id the sequence has not reached.
const UNREACHED: u32 = u32::MAX;

/// One distinct step coefficient of [`SharedIntern`]: the value, its hash
/// ([`coefficient_hash`]) and what the recorder computes for a new value
/// (validation, constant test and probe values), computed by the worker
/// that met the value first.
pub(crate) struct InternEntry {
    /// memlow2: the value encoded, in RAM or in the table's file, and the
    /// digest of its encoding (`shared_spill.rs`): 64 bytes in all, no
    /// inline `Coefficient`.
    value: shared_spill::Value,
    digest: u128,
    hash: u64,
    /// memlow2: the error boxed (an entry holds the 24-byte result, not the
    /// size of a `ReductionError`).
    probe: Result<(bool, [Fe; PROBES]), Box<ReductionError>>,
}

/// rr-par2 (`RUSTRED_ORDERED_PRESTAGE=1`): a concurrent table of the
/// distinct step coefficients of one request, filled by the workers that
/// compute the steps. An id names an equivalence class of `==`, exactly the
/// classes of the recorder's own table; the recorder still assigns its
/// references in the order of the sequential merge (first occurrence), so the
/// trace is the one recorded without the table. The workers do the hashing,
/// the equality probes, the validation and the probe evaluation of new
/// values; the scheduler then maps an id to its reference with one index.
pub(crate) struct SharedIntern {
    context: CoefficientContext,
    limits: ExactAlgebraLimits,
    probe_field: Zp64,
    probe_points: [Fe; PROBES],
    shards: Vec<std::sync::Mutex<InternShard>>,
    /// par-merge: a process-unique number of this table (keys the workers'
    /// front caches, [`FRONT`]).
    serial: u64,
    /// memlow2: the encoded values (in RAM, or in a file when a trace spill or
    /// resume directory exists).
    values: std::sync::Arc<shared_spill::SharedValues>,
}

/// par-merge: tables created in this process ([`SharedIntern::serial`]).
static INTERN_TABLES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// par-merge: entries of a worker's front cache of [`SharedIntern`] ids.
const FRONT_ENTRIES: usize = 4096;

type FrontEntry = Option<(u64, u32, std::sync::Arc<InternEntry>)>;

thread_local! {
    /// par-merge: this thread's direct-mapped cache of the ids it looked up
    /// in one table (its serial): a hit reads the entry (value and probes)
    /// without the shard lock. The frequent step coefficients of a window
    /// hash to few shards; at 32 threads most workers waited on their
    /// mutexes (gdb backtraces of the 4L bucket requests).
    static FRONT: std::cell::RefCell<(u64, Vec<FrontEntry>)> =
        const { std::cell::RefCell::new((0, Vec::new())) };
}

/// memlow1: drop this thread's front cache of shared-table ids (a worker at
/// the end of a forward pass): its entries hold exact coefficients of a table
/// the replay never reads. The next lookup starts a fresh cache.
pub(crate) fn release_front() {
    FRONT.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            *cache = (0, Vec::new());
        }
    });
}

/// memlow1: a new dictionary entry, its own copy or the workers' entry.
enum NewEntry<'a> {
    Owned(&'a Coefficient),
    Shared(std::sync::Arc<InternEntry>),
}

#[derive(Default)]
struct InternShard {
    table: HashTable<u32>,
    entries: Vec<std::sync::Arc<InternEntry>>,
}

impl SharedIntern {
    fn shard_of(hash: u64) -> usize {
        ((hash >> 40) as usize) & (INTERN_SHARDS - 1)
    }

    fn lock(&self, shard: usize) -> std::sync::MutexGuard<'_, InternShard> {
        self.shards[shard]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The id of `coefficient` (hash `hash` = [`coefficient_hash`]).
    pub(crate) fn id(&self, coefficient: &Coefficient, hash: u64) -> u32 {
        self.id_with(coefficient, hash, |_| ()).0
    }

    /// fwd-opt: [`Self::id`] and the probe values of the value, read under
    /// the same lock (zero probes when the value fails validation or its
    /// probe: the recorder reports that error when the sequence reaches the
    /// id).
    pub(crate) fn id_probe(&self, coefficient: &Coefficient, hash: u64) -> (u32, Probe) {
        let zero = [self.probe_field.zero(); PROBES];
        self.id_with(coefficient, hash, |entry| match &entry.probe {
            Ok((_, values)) => *values,
            Err(_) => zero,
        })
    }

    fn id_with<R>(
        &self,
        coefficient: &Coefficient,
        hash: u64,
        read: impl Fn(&InternEntry) -> R,
    ) -> (u32, R) {
        let front = (hash as usize ^ (hash >> 32) as usize) & (FRONT_ENTRIES - 1);
        // memlow2: the looked-up value's digest, computed once if it meets a
        // spilled value of the same hash.
        let digest = std::cell::Cell::new(None);
        let hit = FRONT.with(|cache| {
            let cache = cache.borrow();
            if cache.0 != self.serial {
                return None;
            }
            match &cache.1[front] {
                Some((cached, id, entry))
                    if *cached == hash && entry.digest == shared_spill::digest_of(coefficient, &digest) =>
                {
                    Some((*id, read(entry)))
                }
                _ => None,
            }
        });
        if let Some(hit) = hit {
            return hit;
        }
        let (id, value, entry) = self.id_locked(coefficient, hash, &read, &digest);
        FRONT.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.0 != self.serial {
                cache.0 = self.serial;
                cache.1.clear();
                cache.1.resize(FRONT_ENTRIES, None);
            }
            cache.1[front] = Some((hash, id, entry));
        });
        (id, value)
    }

    /// [`Self::id_with`] under the shard lock; also returns the entry.
    fn id_locked<R>(
        &self,
        coefficient: &Coefficient,
        hash: u64,
        read: &impl Fn(&InternEntry) -> R,
        digest: &std::cell::Cell<Option<u128>>,
    ) -> (u32, R, std::sync::Arc<InternEntry>) {
        let shard = Self::shard_of(hash);
        let find = |guard: &InternShard| {
            let entries = &guard.entries;
            guard
                .table
                .find(hash, |&index| {
                    entries[index as usize].digest == shared_spill::digest_of(coefficient, digest)
                })
                .copied()
        };
        {
            let guard = self.lock(shard);
            if let Some(index) = find(&guard) {
                let entry = &guard.entries[index as usize];
                return (
                    (index << INTERN_SHARD_BITS) | shard as u32,
                    read(entry),
                    std::sync::Arc::clone(entry),
                );
            }
        }
        // A new value: validate and evaluate outside the lock.
        crate::prof!(InternNew);
        let probe = self
            .context
            .validate_with_limits(coefficient, self.limits)
            .map_err(ReductionError::from)
            .and_then(|()| {
                let dense = DenseRational::from_coefficient(coefficient);
                let values = evaluate_probe(&self.probe_field, &self.probe_points, &dense)?;
                Ok((dense.is_constant(), values))
            })
            .map_err(Box::new);
        // memlow2: a new value is encoded (and written to the file) outside
        // the lock (one another worker inserted meanwhile leaves unused bytes).
        let (stored, stored_digest) = self.values.store(coefficient);
        let mut guard = self.lock(shard);
        if let Some(index) = find(&guard) {
            let entry = &guard.entries[index as usize];
            return (
                (index << INTERN_SHARD_BITS) | shard as u32,
                read(entry),
                std::sync::Arc::clone(entry),
            );
        }
        let index = u32::try_from(guard.entries.len())
            .ok()
            .filter(|&index| index < (1 << (32 - INTERN_SHARD_BITS)) - 1)
            .expect("fewer than 2^26 distinct step coefficients per intern shard");
        let entry = InternEntry {
            value: stored,
            digest: stored_digest,
            hash,
            probe,
        };
        let value = read(&entry);
        let entry = std::sync::Arc::new(entry);
        guard.entries.push(std::sync::Arc::clone(&entry));
        let InternShard { table, entries } = &mut *guard;
        table.insert_unique(hash, index, |&i| entries[i as usize].hash);
        ((index << INTERN_SHARD_BITS) | shard as u32, value, entry)
    }

    fn entry(&self, id: u32) -> std::sync::Arc<InternEntry> {
        let shard = id as usize & (INTERN_SHARDS - 1);
        std::sync::Arc::clone(&self.lock(shard).entries[(id >> INTERN_SHARD_BITS) as usize])
    }
}

/// The probe values of an exact coefficient: its value at the probe points
/// modulo the probe prime.
fn evaluate_probe(
    field: &Zp64,
    points: &[Fe; PROBES],
    dense: &DenseRational,
) -> Result<[Fe; PROBES], ReductionError> {
    if dense.is_constant() {
        let numerator = reduce(field, &dense.numerator[0]);
        let denominator = reduce(field, &dense.denominator[0]);
        if field.is_zero(&denominator) {
            return Err(error(
                "probe prime divides a constant coefficient denominator",
            ));
        }
        return Ok([field.div(&numerator, &denominator); PROBES]);
    }
    let numerator: Vec<Fe> = dense.numerator.iter().map(|c| reduce(field, c)).collect();
    let denominator: Vec<Fe> = dense.denominator.iter().map(|c| reduce(field, c)).collect();
    let mut values = [field.zero(); PROBES];
    for (value, &x) in values.iter_mut().zip(points) {
        let den = field::horner(field, &denominator, x);
        if field.is_zero(&den) {
            return Err(error(
                "a probe point is a pole of a step coefficient; change the seed",
            ));
        }
        *value = field.div(&field::horner(field, &numerator, x), &den);
    }
    Ok(values)
}

impl ModularRecorder {
    /// The first round of a polynomial lift: `Some(n)` requests at least `n`
    /// primes (one pass of up to `lanes` lanes) whatever the thread count.
    pub(crate) fn set_modular_round(&mut self, round: Option<usize>) {
        self.modular_round = round;
    }

    /// rr-par: replay jobs run on the whole modular pool
    /// (`OrderedTuning::par_replay`).
    pub(crate) fn set_par_replay(&mut self, par_replay: bool) {
        self.par_replay = par_replay;
    }

    /// rr-par2: create (or drop) the table the workers intern step
    /// coefficients into (`OrderedTuning::prestage`); before any step.
    pub(crate) fn set_tadic_variants(&mut self, variants: Option<tadic::TadicVariants>) {
        self.tadic_variants = variants;
    }

    pub(crate) fn set_prestage(&mut self, prestage: bool) {
        self.shared = prestage.then(|| {
            std::sync::Arc::new(SharedIntern {
                context: self.context.clone(),
                limits: self.limits,
                probe_field: self.probe_field.clone(),
                probe_points: self.probe_points,
                shards: (0..INTERN_SHARDS).map(|_| Default::default()).collect(),
                serial: INTERN_TABLES.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                values: shared_spill::SharedValues::for_new_table(self.context.zero()),
            })
        });
        // memlow2: the recorder reads the table's encoded values back.
        if let Some(shared) = &self.shared {
            self.entries.bind_shared(std::sync::Arc::clone(&shared.values));
        }
    }

    pub(crate) fn try_new(
        context: &CoefficientContext,
        limits: ReductionLimits,
        common: ModularCommon,
        lifter: Lifter,
    ) -> Result<Self, ReductionError> {
        common.validate().map_err(error)?;
        lifter.validate().map_err(error)?;
        check_context(context)?;
        // Probe primes come from a range disjoint from reconstruction primes.
        let mut rng = StdRng::seed_from_u64(common.seed ^ 0x7072_6f62_6573);
        let start = (1u64 << 61) + (rng.random::<u64>() >> 4);
        let prime = PrimeIteratorU64::new(start)
            .next()
            .ok_or_else(|| error("no probe prime"))?;
        let probe_field = Zp64::new(prime);
        let probe_points =
            std::array::from_fn(|_| probe_field.to_element(rng.random_range(2..prime)));
        let mut recorder = Self {
            common,
            lifter,
            context: context.clone(),
            limits: limits.exact_algebra,
            probe_field,
            probe_points,
            table: HashTable::new(),
            entries: Default::default(),
            entry_refs: Vec::new(),
            entry_hashes: Vec::new(),
            constant_probe: Vec::new(),
            polynomial_probe: Vec::new(),
            constant_count: 0,
            polynomial_count: 0,
            ops: Vec::new(),
            phase_starts: Vec::new(),
            free_slots: Vec::new(),
            next_slot: 0,
            terminal_slots: 0,
            lookups: 0,
            started: Instant::now(),
            tadic_variants: None,
            modular_round: None,
            par_replay: false,
            shared: None,
            shared_refs: vec![Vec::new(); INTERN_SHARDS],
            handles: Default::default(),
            multi_inputs: None,
            multi_probes: Default::default(),
            guard_pops: 0,
            guard_log: None,
            spill: match spill::spill_dir() {
                Some(dir) => Some(std::sync::Arc::new(std::sync::Mutex::new(
                    spill::Spill::create(dir)?,
                ))),
                None => None,
            },
        };
        if let Some(dir) = spill::spill_dir() {
            recorder.entries.enable_spill(&dir, context.zero());
        }
        Ok(recorder)
    }

    /// Ops recorded so far (spilled and in memory).
    fn op_count(&self) -> usize {
        self.ops.len()
            + self
                .spill
                .as_ref()
                .map_or(0, |s| s.lock().map_or(0, |s| s.flushed))
    }

    /// 12d2: the request directory of a resumable record (its state and
    /// trace are removed once the result exists).
    pub(crate) fn resume_dir(&self) -> Option<std::path::PathBuf> {
        self.spill
            .as_ref()
            .and_then(|s| s.lock().ok().and_then(|s| s.kept_dir()))
    }

    /// The whole trace as one store (spilled file mapped, or the Vec).
    fn take_op_store(&mut self) -> Result<spill::OpStore, ReductionError> {
        match self.spill.take() {
            Some(spill) => {
                let spill = std::sync::Arc::try_unwrap(spill)
                    .map_err(|_| error("trace spill still shared"))?
                    .into_inner()
                    .map_err(|_| error("trace spill poisoned"))?;
                spill.finish(&mut self.ops)
            }
            None => Ok(spill::OpStore::from(std::mem::take(&mut self.ops))),
        }
    }

    /// Channel replay: the probes of `channels` mixed with `lambdas`, per
    /// key of `order` (admission order). `None` when a key's mix vanishes
    /// at every probe point (the caller falls back).
    pub(crate) fn set_multi_probes<K: Ord>(
        &mut self,
        order: &[K],
        channels: &[BTreeMap<K, Coefficient>],
        lambdas: &[u64],
    ) -> Result<bool, ReductionError> {
        let mut probes = std::collections::VecDeque::with_capacity(order.len());
        for key in order {
            let mut mixed = [self.probe_field.zero(); PROBES];
            for (channel, &lambda) in channels.iter().zip(lambdas) {
                if let Some(value) = channel.get(key) {
                    if value.is_zero() {
                        continue;
                    }
                    let values = self.evaluate_probe(&DenseRational::from_coefficient(value))?;
                    let lambda = self.probe_field.to_element(lambda);
                    for (m, v) in mixed.iter_mut().zip(values) {
                        let term = self.probe_field.mul(&lambda, &v);
                        *m = self.probe_field.add(&*m, &term);
                    }
                }
            }
            if mixed.iter().all(|v| self.probe_field.is_zero(v)) {
                return Ok(false);
            }
            probes.push_back(mixed);
        }
        self.multi_probes = probes;
        Ok(true)
    }

    /// vk5l-physrun channel replay: a recorder holding only what one
    /// channel's sliced `ops` reference: coefficients renumbered densely in
    /// first-use order (constants and polynomials apart), inputs replaced by
    /// the channel's (`patched`, by entry index).
    fn compact_for_channel(
        &self,
        mut ops: Vec<Op>,
        patched: &std::collections::HashMap<u32, Coefficient>,
        entry_of: &std::collections::HashMap<u32, u32>,
    ) -> Result<Self, ReductionError> {
        let mut compactor = ChannelCompactor::new(patched, entry_of);
        for op in &mut ops {
            compactor.renumber(self, op)?;
        }
        let mut copy = compactor.into_channel(self);
        copy.ops = ops;
        Ok(copy)
    }

    /// A copy of everything `finish` reads, without the trace ops.
    fn clone_for_channel(&self) -> Self {
        Self {
            ops: Vec::new(),
            common: self.common,
            lifter: self.lifter,
            context: self.context.clone(),
            limits: self.limits,
            probe_field: self.probe_field.clone(),
            probe_points: self.probe_points,
            table: HashTable::new(),
            entries: Default::default(),
            entry_refs: Vec::new(),
            entry_hashes: Vec::new(),
            constant_probe: Vec::new(),
            polynomial_probe: Vec::new(),
            constant_count: self.constant_count,
            polynomial_count: self.polynomial_count,
            phase_starts: Vec::new(),
            free_slots: Vec::new(),
            next_slot: self.next_slot,
            terminal_slots: self.terminal_slots,
            lookups: self.lookups,
            started: self.started,
            modular_round: self.modular_round,
            par_replay: self.par_replay,
            shared: None,
            shared_refs: Vec::new(),
            handles: Default::default(),
            multi_inputs: None,
            multi_probes: Default::default(),
            guard_pops: 0,
            guard_log: None,
            spill: None,
            tadic_variants: None,
        }
    }

    /// vk5l-physrun channel replay: admit every input as its own entry, so
    /// that [`Self::finish_channels`] can replay the trace with other inputs.
    pub(crate) fn set_multi(&mut self) {
        self.multi_inputs = Some(Vec::new());
    }

    /// opcount1 grouped rows: log the guard indices of every popped step,
    /// so that [`Self::finish_channels`] can tell each channel the guards of
    /// the steps it really expands (its own nonzero conditions).
    pub(crate) fn set_step_guard_log(&mut self) {
        self.guard_log = Some(Vec::new());
    }

    /// vk5l-physrun channel replay: the trace recorded once replayed per
    /// channel, the admitted inputs replaced by `patches[c]` (same order as
    /// admitted). The trace is linear in its inputs; a zero decision of the
    /// recording that does not hold for a channel fails that channel's
    /// replay (`Cancel` checks), and the caller falls back.
    ///
    /// opcount1 grouped rows: with the step guard log on
    /// ([`Self::set_step_guard_log`]) it also returns, per channel, the
    /// indices of the guards (into the request's merged nonzero conditions)
    /// of the steps that channel really expands, deduplicated in pop order:
    /// exactly the conditions a reduction of the channel's inputs alone
    /// merges (see [`Self::channel_guards`]).
    ///
    /// pbatch1 R1: `echoes[c]` (one per patch) comes back with channel `c`'s
    /// output; also returns the wall seconds of the per-input guard pass. An
    /// erasure of the mix that fails for channel `c` (guard pass or replay) is
    /// a decline of the joint route ([`channels::declined`]).
    #[allow(clippy::type_complexity)]
    pub(crate) fn finish_channels(
        mut self,
        terms: BTreeMap<IntegralKey, ModularWeight>,
        patches: Vec<Vec<Coefficient>>,
        echoes: Vec<[u8; 32]>,
    ) -> Result<(Vec<ChannelFinished>, Option<Vec<Vec<u32>>>, f64), ReductionError> {
        let inputs = self
            .multi_inputs
            .take()
            .ok_or_else(|| error("channel replay without channel inputs"))?;
        if echoes.len() != patches.len() {
            return Err(error("channel replay: echoes of another count"));
        }
        // reference -> entry index (constants and polynomials apart).
        let mut entry_of =
            std::collections::HashMap::<u32, u32>::with_capacity(self.entry_refs.len());
        for (index, reference) in self.entry_refs.iter().enumerate() {
            entry_of.insert(reference.0, index as u32);
        }
        let all = self.take_op_store()?;
        if statistics_requested() {
            // opcount1 (piece 8): the joint program of a channel request (the
            // mixed recording every channel is sliced from), as one line of
            // the modular statistics: op count, slots, dictionary entries and
            // an FNV-1a digest of the op words, so that recordings through the
            // journaled and the pipelined pass can be compared.
            let mut digest: u64 = 0xcbf2_9ce4_8422_2325;
            for op in all.iter() {
                digest = (digest ^ ((u64::from(op.raw().0) << 32) | u64::from(op.raw().1)))
                    .wrapping_mul(0x0000_0100_0000_01b3);
            }
            report_line(&format!(
                "{{\"stage\":\"joint\",\"ops\":{},\"peak_slots\":{},\"entries\":{},\"ops_digest\":\"{digest:016x}\"}}",
                all.len(),
                self.next_slot,
                self.entry_refs.len(),
            ));
        }
        // pbatch1 R1: the guard pass's wall seconds (0 without it).
        let mut guard_seconds = 0.0;
        let (guards, expands) = match self.guard_log.take() {
            Some(log) => {
                let started = std::time::Instant::now();
                let (guards, expands) = self.channel_guards(&all, &patches, &log)?;
                guard_seconds = started.elapsed().as_secs_f64();
                (Some(guards), Some(expands))
            }
            None => (None, None),
        };
        // opcount1 (piece 8): what only the forward pass and the guard pass
        // above read goes before the channel replays, as `finish` drops it
        // before a request's replay: the handle on the workers' shared
        // coefficient table and its id map, the interning table and hashes,
        // the probe values of every coefficient, the free slots, the light
        // handles. The channel copies are compacted from `entries` and
        // `entry_refs` (kept; a shared entry holds its own `Arc`). Nothing
        // else reads these fields: the workers hold their own handles on the
        // table, never the recorder.
        self.shared = None;
        self.shared_refs = Vec::new();
        self.table = HashTable::new();
        self.entry_hashes = Vec::new();
        self.polynomial_probe = Vec::new();
        self.constant_probe = Vec::new();
        self.free_slots = Vec::new();
        self.handles = Default::default();
        let mut out = Vec::with_capacity(patches.len());
        for (channel, (patch, echo)) in patches.into_iter().zip(echoes).enumerate() {
            let started = std::time::Instant::now();
            if patch.len() != inputs.len() {
                return Err(error("a channel patch of another length"));
            }
            let live: Vec<bool> = patch.iter().map(|c| !c.is_zero()).collect();
            let channel_expands = expands.as_ref().map(|bits| bits[channel].as_slice());
            let (slots, terminal_slots) = (self.next_slot as usize, self.terminal_slots as usize);
            let validate = |patch: &[Coefficient]| -> Result<(), ReductionError> {
                for coefficient in patch {
                    self.context
                        .validate_with_limits(coefficient, self.limits)
                        .map_err(ReductionError::from)?;
                }
                Ok(())
            };
            let patched: std::collections::HashMap<u32, Coefficient> =
                inputs.iter().copied().zip(patch.iter().cloned()).collect();
            // opcount1 grouped rows: with a trace spill directory, the
            // channel's sliced trace goes to a spill file too and the replay
            // maps it, as a single request's trace (no in-memory copy of a
            // channel's trace during its replay). walk1 (batch-5 EN-4): the
            // slice streams there through the coefficient renumbering, one
            // block of ops at a time, instead of being collected whole first
            // (node 178: 54.5 GiB of sliced ops resident before the flush);
            // the same ops in the same order, so the same file.
            let (mut copy, sliced) = if guards.is_some()
                && let Some(dir) = spill::spill_dir()
            {
                let mut channel_spill = spill::Spill::create(dir)?;
                let mut compactor = ChannelCompactor::new(&patched, &entry_of);
                let block_ops = spill::block_ops();
                let mut block = Vec::with_capacity(block_ops.min(all.len()));
                let sliced = slice_channel_into(
                    &all,
                    &live,
                    slots,
                    terminal_slots,
                    channel_expands,
                    |mut op| {
                        compactor.renumber(&self, &mut op)?;
                        block.push(op);
                        if block.len() >= block_ops {
                            channel_spill.flush(&mut block)?;
                        }
                        Ok(())
                    },
                )?;
                validate(&patch)?;
                channel_spill.flush(&mut block)?;
                let mut copy = compactor.into_channel(&self);
                copy.spill = Some(std::sync::Arc::new(std::sync::Mutex::new(channel_spill)));
                (copy, sliced)
            } else {
                let sliced = slice_channel(&all, &live, slots, terminal_slots, channel_expands)?;
                validate(&patch)?;
                let copy = self.compact_for_channel(sliced.ops, &patched, &entry_of)?;
                (copy, sliced.shape)
            };
            copy.next_slot = sliced.slots;
            copy.terminal_slots = sliced.terminal_slots;
            let channel_terms: BTreeMap<IntegralKey, ModularWeight> = terms
                .iter()
                .filter_map(|(key, weight)| {
                    let mapped = *sliced.term_map.get(weight.slot as usize)?;
                    (mapped != u32::MAX).then(|| {
                        (
                            key.clone(),
                            ModularWeight {
                                slot: mapped,
                                probe: weight.probe,
                            },
                        )
                    })
                })
                .collect();
            // pbatch1 R1: an erasure of the mix that does not hold for this
            // channel at a replay point (its `Cancel` check) declines the
            // joint route; every other failure stays an error.
            let (finished, statistics) =
                copy.finish(channel_terms, None, None)
                    .map_err(|failure| match &failure {
                        ReductionError::ModularWeights { detail }
                            if detail == ZERO_DECISION_REPLAY
                                || detail == ZERO_DECISION_POLYNOMIAL =>
                        {
                            channels::declined(
                                channels::Decline::MixErasureFails { replay: true },
                                Some(channel),
                                failure,
                            )
                        }
                        _ => failure,
                    })?;
            out.push(ChannelFinished {
                echo,
                finished,
                statistics,
                seconds: started.elapsed().as_secs_f64(),
            });
        }
        Ok((out, guards, guard_seconds))
    }

    /// opcount1 grouped rows: which popped steps each channel really expands,
    /// and so which guards it merges. The recorded ops are run once at the
    /// recorder's own probe points, modulo its probe prime, with one lane per
    /// channel and point (the k-th `Init` takes the k-th input of the
    /// channel's patch): the weight a channel has at a `Pop` is the weight a
    /// reduction of its inputs alone has at that key, and that reduction
    /// expands the key exactly when this weight is nonzero at the probe
    /// points (the recorder's erasure rule: a weight that is zero there is
    /// erased instead). Popped keys come in one order whatever the other
    /// inputs, so the channel's steps are its own steps, in its own order,
    /// and its guards, deduplicated in pop order, are the nonzero conditions
    /// of its own reduction. A `Cancel` of the mix that does not hold for a
    /// channel is refused here (the replay would refuse it too). Also returns,
    /// per channel, the bits of the pops it expands (`slice_channel` drops the
    /// steps it does not: their weight for it is zero).
    fn channel_guards(
        &self,
        ops: &[Op],
        patches: &[Vec<Coefficient>],
        log: &[(u32, u32)],
    ) -> Result<(Vec<Vec<u32>>, Vec<Vec<u64>>), ReductionError> {
        let channels = patches.len();
        let lanes = channels * PROBES;
        let field = &self.probe_field;
        let zero = field.zero();
        let mut inputs: Vec<Vec<[Fe; PROBES]>> = Vec::with_capacity(channels);
        for patch in patches {
            let mut values = Vec::with_capacity(patch.len());
            for coefficient in patch {
                values.push(if coefficient.is_zero() {
                    [zero; PROBES]
                } else {
                    self.evaluate_probe(&DenseRational::from_coefficient(coefficient))?
                });
            }
            inputs.push(values);
        }
        let pops = usize::try_from(self.guard_pops)
            .ok()
            .filter(|&pops| pops < u32::MAX as usize)
            .ok_or_else(|| error("channel guards: too many popped steps"))?;
        let words = pops.div_ceil(64).max(1);
        let mut live = vec![0u64; channels * words];
        let mut weights = vec![zero; (self.next_slot as usize).max(1) * lanes];
        let mut active = vec![zero; lanes];
        let (mut pop, mut init) = (0usize, 0usize);
        for op in ops {
            let slot = op.slot();
            match op.tag() {
                OpTag::Init => {
                    for (channel, values) in inputs.iter().enumerate() {
                        let value = values
                            .get(init)
                            .ok_or_else(|| error("channel guards: an Init beyond the inputs"))?;
                        let at = slot * lanes + channel * PROBES;
                        weights[at..at + PROBES].copy_from_slice(value);
                    }
                    init += 1;
                }
                OpTag::Pop => {
                    if pop >= pops {
                        return Err(error("channel guards: more Pop ops than popped steps"));
                    }
                    active.copy_from_slice(&weights[slot * lanes..(slot + 1) * lanes]);
                    for channel in 0..channels {
                        let values = &active[channel * PROBES..(channel + 1) * PROBES];
                        if values.iter().any(|value| !field.is_zero(value)) {
                            live[channel * words + pop / 64] |= 1 << (pop % 64);
                        }
                    }
                    pop += 1;
                }
                OpTag::New | OpTag::Add => {
                    let value = self.probe(op.coefficient());
                    let assign = op.tag() == OpTag::New;
                    let at = slot * lanes;
                    for lane in 0..lanes {
                        let term = field.mul(&active[lane], &value[lane % PROBES]);
                        weights[at + lane] = if assign {
                            term
                        } else {
                            field.add(&weights[at + lane], &term)
                        };
                    }
                }
                OpTag::Cancel => {
                    if let Some(lane) = weights[slot * lanes..(slot + 1) * lanes]
                        .iter()
                        .position(|value| !field.is_zero(value))
                    {
                        return Err(channels::declined(
                            channels::Decline::MixErasureFails { replay: false },
                            Some(lane / PROBES),
                            error(
                                "channel guards: an erasure of the mix does not hold for a channel",
                            ),
                        ));
                    }
                }
                OpTag::TermNew | OpTag::TermAdd | OpTag::TermCancel => {}
            }
        }
        if pop != pops {
            return Err(error("channel guards: Pop ops and popped steps differ"));
        }
        let guards = log
            .iter()
            .map(|&(_, guard)| guard as usize + 1)
            .max()
            .unwrap_or(0);
        let mut out = Vec::with_capacity(channels);
        for channel in 0..channels {
            let mut seen = vec![false; guards];
            let mut list = Vec::new();
            for &(pop, guard) in log {
                if pop == u32::MAX || guard == u32::MAX {
                    return Err(error("channel guards: the guard log overflowed"));
                }
                let (pop, guard) = (pop as usize, guard as usize);
                if live[channel * words + pop / 64] >> (pop % 64) & 1 == 1 && !seen[guard] {
                    seen[guard] = true;
                    list.push(guard as u32);
                }
            }
            out.push(list);
        }
        // Per channel, which pops it expands (for the numeric slice).
        let expands = live.chunks(words).map(<[u64]>::to_vec).collect();
        Ok((out, expands))
    }

    /// rr-par2: the table step sources intern into (prestage only).
    pub(crate) fn shared_intern(&self) -> Option<std::sync::Arc<SharedIntern>> {
        self.shared.clone()
    }

    /// The reference of a shared-table id: from the cache once the sequence
    /// reached the id, else interned now exactly as `intern_hashed` would
    /// intern the value (same table probe, same validation and probe results).
    fn intern_id(&mut self, id: u32) -> Result<CoefRef, ReductionError> {
        let shard = id as usize & (INTERN_SHARDS - 1);
        let index = (id >> INTERN_SHARD_BITS) as usize;
        if let Some(&reference) = self.shared_refs[shard].get(index)
            && reference != UNREACHED
        {
            self.lookups += 1;
            return Ok(CoefRef(reference));
        }
        let entry = self
            .shared
            .as_ref()
            .ok_or_else(|| error("a shared coefficient id without its table"))?
            .entry(id);
        let reference = self.intern_entry(entry)?;
        let refs = &mut self.shared_refs[shard];
        if refs.len() <= index {
            refs.resize(index + 1, UNREACHED);
        }
        refs[index] = reference.0;
        Ok(reference)
    }

    /// `intern_hashed` of an entry whose validation and probe were computed
    /// by a worker; a new value is stored as that entry itself (memlow1: one
    /// exact copy per coefficient in a threaded walk).
    fn intern_entry(
        &mut self,
        entry: std::sync::Arc<InternEntry>,
    ) -> Result<CoefRef, ReductionError> {
        self.lookups += 1;
        let entries = &self.entries;
        if let Some(&index) = self
            .table
            .find(entry.hash, |&index| entries.eq_entry(index, &entry))
        {
            return Ok(self.entry_refs[index as usize]);
        }
        crate::prof!(InternNew);
        let (constant, values) = entry.probe.clone().map_err(|error| *error)?;
        let hash = entry.hash;
        self.push_new(NewEntry::Shared(entry), hash, constant, values)
    }

    /// Store a new distinct coefficient (validated, with its probe values).
    fn push_new(
        &mut self,
        coefficient: NewEntry<'_>,
        hash: u64,
        constant: bool,
        values: [Fe; PROBES],
    ) -> Result<CoefRef, ReductionError> {
        let reference = if constant {
            self.constant_probe.push(values[0]);
            let reference = CoefRef(self.constant_count | CONSTANT_FLAG);
            self.constant_count += 1;
            if self.constant_count >= COEFFICIENT_INDEX_LIMIT {
                return Err(coefficient_limit_error("constant"));
            }
            reference
        } else {
            self.polynomial_probe.push(values);
            let reference = CoefRef(self.polynomial_count);
            self.polynomial_count += 1;
            if self.polynomial_count >= COEFFICIENT_INDEX_LIMIT {
                return Err(coefficient_limit_error("polynomial"));
            }
            reference
        };
        let index = u32::try_from(self.entries.len())
            .map_err(|_| error("too many distinct coefficients"))?;
        match coefficient {
            NewEntry::Owned(coefficient) => self.entries.push(coefficient)?,
            NewEntry::Shared(entry) => self.entries.push_shared(entry),
        }
        self.entry_refs.push(reference);
        self.entry_hashes.push(hash);
        let hashes = &self.entry_hashes;
        self.table
            .insert_unique(hash, index, |&i| hashes[i as usize]);
        Ok(reference)
    }

    fn intern(&mut self, coefficient: &Coefficient) -> Result<CoefRef, ReductionError> {
        self.intern_hashed(coefficient, FxBuild.hash_one(coefficient))
    }

    /// `intern` with the coefficient's hash ([`coefficient_hash`]).
    fn intern_hashed(
        &mut self,
        coefficient: &Coefficient,
        hash: u64,
    ) -> Result<CoefRef, ReductionError> {
        self.lookups += 1;
        let entries = &self.entries;
        let cache = std::cell::Cell::new(None);
        if let Some(&index) = self
            .table
            .find(hash, |&index| entries.eq_at(index, coefficient, &cache))
        {
            return Ok(self.entry_refs[index as usize]);
        }
        // Validation depends only on the value, so one check per distinct
        // coefficient covers every occurrence.
        crate::prof!(InternNew);
        self.context
            .validate_with_limits(coefficient, self.limits)
            .map_err(ReductionError::from)?;
        let dense = DenseRational::from_coefficient(coefficient);
        let values = self.evaluate_probe(&dense)?;
        self.push_new(
            NewEntry::Owned(coefficient),
            hash,
            dense.is_constant(),
            values,
        )
    }

    /// The probe values of an exact coefficient: its value at the probe
    /// points modulo the probe prime.
    fn evaluate_probe(&self, dense: &DenseRational) -> Result<[Fe; PROBES], ReductionError> {
        evaluate_probe(&self.probe_field, &self.probe_points, dense)
    }

    #[inline]
    fn probe(&self, reference: CoefRef) -> [Fe; PROBES] {
        if reference.is_constant() {
            [self.constant_probe[reference.index()]; PROBES]
        } else {
            self.polynomial_probe[reference.index()]
        }
    }

    fn allocate(&mut self) -> Result<u32, ReductionError> {
        if let Some(slot) = self.free_slots.pop() {
            return Ok(slot);
        }
        let slot = self.next_slot;
        if slot >= SLOT_LIMIT {
            return Err(error(format!(
                "too many simultaneously live frontier slots (at most {})",
                SLOT_LIMIT - 1
            )));
        }
        self.next_slot += 1;
        Ok(slot)
    }

    fn scaled(&self, weight: &ModularWeight, reference: CoefRef) -> [Fe; PROBES] {
        let values = self.probe(reference);
        std::array::from_fn(|i| self.probe_field.mul(&weight.probe[i], &values[i]))
    }

    fn add_probe(&self, existing: &mut ModularWeight, contribution: &ModularContribution) -> bool {
        for (value, added) in existing.probe.iter_mut().zip(contribution.probe) {
            *value = self.probe_field.add(&*value, &added);
        }
        existing
            .probe
            .iter()
            .all(|value| self.probe_field.is_zero(value))
    }

    /// Evaluate the trace modulo primes and lift the live terminal
    /// accumulators over Q, or, when `composer` supplies a plan for them,
    /// only their composition (compose before lift, `composition.rs`).
    /// helper-vh2 `Tadic`: replay the series of the live terminals to
    /// `tadic_targets` (per terminal in key order; default: the order of the
    /// options) and return them unlifted.
    pub(crate) fn finish(
        mut self,
        terms: BTreeMap<IntegralKey, ModularWeight>,
        composer: Option<&dyn OrderedTerminalComposer>,
        tadic_targets: Option<&[i32]>,
    ) -> Result<(Finished, ModularStatistics), ReductionError> {
        crate::prof!(FinPrepare);
        // memlow1: the workers' shared table of distinct step coefficients (a
        // second exact copy of every coefficient interned here, rr-par2) and
        // the reference of each of its ids serve the forward pass only; the
        // caller drops its own handle on the table before the replay too.
        self.shared = None;
        self.shared_refs = Vec::new();
        // memlow1: the forward pass's own lookup tables (the probe values of
        // every distinct coefficient, the free slots, the light handles) are
        // not read by the replay or the lift either.
        self.polynomial_probe = Vec::new();
        self.constant_probe = Vec::new();
        self.free_slots = Vec::new();
        self.handles = Default::default();
        // Resumable sampled replay: the request's resume directory (taken
        // before the trace store is), when its final state is there.
        let point_store_dir = self
            .resume_dir()
            .filter(|dir| dir.join("state.bin").exists());
        let record_seconds = self.started.elapsed().as_secs_f64();
        let prepare = Instant::now();
        let constant_total = self.constant_count as usize;
        let polynomial_total = self.polynomial_count as usize;
        let mut constants = vec![(Integer::zero(), Integer::one()); constant_total];
        // memlow1 item (i): the dense forms go into one compact table, in
        // reference order (polynomial references are numbered in interning
        // order, which is the dictionary's order).
        let mut polynomials = DenseTable::with_capacity(polynomial_total);
        // memlow1: the dictionary is converted entry by entry, each exact entry
        // leaving the dictionary (RAM or spill file) as its constant or dense
        // form is made, so that the exact and the dense dictionaries are never
        // both whole at the end of the walk. A polynomial lift factors every
        // polynomial coefficient's denominator over one basis, in reference
        // order; it keeps the exact coefficients only until its factor count
        // passes the sampled threshold (the count only grows: from there on the
        // lift replays sampled whatever the rest adds, so factoring stops and
        // every coefficient, earlier ones included, gets its dense form;
        // `basis_factors` then reports the factors found up to the stop).
        self.table = HashTable::new();
        drop(std::mem::take(&mut self.entry_hashes));
        let mut entries = std::mem::take(&mut self.entries);
        let entry_refs = std::mem::take(&mut self.entry_refs);
        let sampled_above = match self.lifter {
            Lifter::Polynomial(_) => polynomial_sampled_above(),
            Lifter::Sampled(_) | Lifter::Tadic(_) => None,
        };
        let mut builder = matches!(self.lifter, Lifter::Polynomial(_)).then(BasisBuilder::default);
        // Polynomial lift, before the switch: (reference index, coefficient).
        let mut kept: Vec<(usize, Coefficient)> = Vec::new();
        let mut switched = false;
        let mut factored_denominators = 0usize;
        let mut factor_seconds = 0.0;
        for (index, reference) in entry_refs.iter().enumerate() {
            if index % FINISH_CHECKPOINT_ENTRIES == 0 {
                crate::resources::checkpoint()?;
            }
            let coefficient = entries.take(index)?;
            if reference.is_constant() {
                constants[reference.index()] = (
                    coefficient.numerator.get_constant(),
                    coefficient.denominator.get_constant(),
                );
                continue;
            }
            match &mut builder {
                Some(builder) if !switched => {
                    crate::prof!(FinFactor);
                    let factoring = Instant::now();
                    // Factoring a denominator is a CAS call: one checkpoint each.
                    crate::resources::checkpoint()?;
                    builder.push(&coefficient)?;
                    factored_denominators += 1;
                    factor_seconds += factoring.elapsed().as_secs_f64();
                    if sampled_above.is_some_and(|above| builder.factor_count() > above) {
                        // prof-j11: over a large factor basis the polynomial
                        // replay costs more than sampling (one-thread p
                        // requests of the six-loop pipeline: 278 factors,
                        // replay 146 s polynomial vs 52 s sampled; 4L top cells
                        // with 84-102 factors are faster polynomial): such a
                        // lift replays as `ModularSampled` with its default
                        // options, from the dense forms of the same
                        // coefficients. Both lifts return the same exact result.
                        switched = true;
                        for (kept_index, kept_coefficient) in kept.drain(..) {
                            in_order(&polynomials, kept_index)?;
                            polynomials.push(&DenseRational::from_coefficient(&kept_coefficient));
                        }
                        kept = Vec::new();
                        in_order(&polynomials, reference.index())?;
                        polynomials.push(&DenseRational::from_coefficient(&coefficient));
                    } else {
                        // p5l-library-3: the polynomial replay reads the
                        // factored basis only; no dense copy of the coefficient.
                        kept.push((reference.index(), coefficient));
                    }
                }
                _ => {
                    in_order(&polynomials, reference.index())?;
                    polynomials.push(&DenseRational::from_coefficient(&coefficient));
                }
            }
        }
        // A polynomial lift that never switched: no dense forms (it replays
        // the factored basis), one empty entry per polynomial.
        let empty = DenseRational {
            numerator: vec![],
            denominator: vec![],
        };
        for (kept_index, _) in &kept {
            in_order(&polynomials, *kept_index)?;
            polynomials.push(&empty);
        }
        if polynomials.len() != polynomial_total {
            return Err(error("the dense table misses polynomial references"));
        }
        polynomials.shrink_to_fit();
        drop(kept);
        drop(entries);
        drop(entry_refs);
        let basis = builder.map(BasisBuilder::finish).unwrap_or_default();
        let lifter = if switched {
            Lifter::Sampled(SampledOptions::default())
        } else {
            self.lifter
        };
        // memlow1: only the polynomial replay reads the factor basis (a dense
        // numerator, a content and the factor exponents of EVERY polynomial
        // coefficient); a lift that replays sampled drops it here instead of
        // holding it through the whole replay. Its sizes stay in the
        // statistics.
        let (basis_factors, basis_linear_factors) = (basis.factor_count(), basis.linear_count());
        let basis = match lifter {
            Lifter::Polynomial(_) => basis,
            Lifter::Sampled(_) | Lifter::Tadic(_) => Basis::default(),
        };
        // p5l-library-3: the exact interned coefficients are not needed by
        // the replay or the lift (their dense / factored forms are): converted
        // and dropped entry by entry above.
        let ops = self.take_op_store()?;
        #[allow(unused_mut)] // re-pointed by the t-adic weight vectors (helper-vh2 B3)
        let mut trace = Trace {
            ops,
            constants,
            polynomials,
            slots: self.next_slot as usize,
            terminal_slots: self.terminal_slots as usize,
            phase_starts: self.phase_starts,
            window: Default::default(),
        };
        #[cfg(test)]
        RECORDED_TRACES.with(|traces| {
            traces
                .borrow_mut()
                .push(trace.canonical_bytes(self.lookups))
        });
        // 12d2 test hook: a replay that stops after its trace is mapped (as a
        // memory bound or an OOM would); the request's state and trace stay.
        if std::env::var("RUSTRED_RESUME_STOP_IN_REPLAY").as_deref() == Ok("1") {
            return Err(error(
                "stopped in the replay (RUSTRED_RESUME_STOP_IN_REPLAY)",
            ));
        }
        let mut statistics = ModularStatistics {
            arithmetic: lifter.name(),
            trace_digest: statistics_digest().then(|| trace.digest()),
            ops: trace.ops.len(),
            constants: constant_total,
            polynomials: polynomial_total,
            peak_slots: trace.slots,
            terminal_slots: trace.terminal_slots,
            output_terminals: terms.len(),
            coefficient_lookups: self.lookups,
            record_seconds,
            prepare_seconds: prepare.elapsed().as_secs_f64(),
            factor_seconds,
            basis_factors,
            basis_linear_factors,
            threads: self.common.threads,
            jobs_on_caller_only: true,
            ..Default::default()
        };
        if super::parstats::enabled() {
            super::parstats::write(&trace.dataflow_profile());
        }
        if let Some(digest) = statistics.trace_digest {
            // The recorded trace before its (long) replay, so that runs stopped
            // during reconstruction can still be compared.
            report_line(&format!(
                "{{\"stage\":\"recorded\",\"ops\":{},\"peak_slots\":{},\"constants\":{},\
                 \"polynomials\":{},\"record_seconds\":{:.6},\"trace_digest\":\"{digest:016x}\"}}",
                statistics.ops,
                statistics.peak_slots,
                statistics.constants,
                statistics.polynomials,
                statistics.record_seconds,
            ));
            // memlow1 (coordinator 2026-12-03): what the coefficient table of
            // every replay batch evaluates.
            report_line(&table_profile(
                &trace.polynomials,
                statistics.basis_factors,
                factored_denominators,
            ));
        }
        let keys: Vec<IntegralKey> = terms.keys().cloned().collect();
        let slots: Vec<usize> = terms.values().map(|w| w.slot as usize).collect();
        // helper-vh2: copy-on-pop (sampled) and take-on-pop (polynomial,
        // t-adic) replays agree only under this discipline; checked on every
        // trace in debug builds, and always before a t-adic replay below.
        #[cfg(debug_assertions)]
        if let Err(violation) = trace.slot_discipline(&slots) {
            panic!("trace slot discipline violated: {violation}");
        }
        if let Lifter::Tadic(options) = self.lifter {
            trace.slot_discipline(&slots).map_err(|violation| {
                error(format!("the t-adic replay refuses the trace: {violation}"))
            })?;
            // helper-vh2: no composition, no lift. TODO(helper-vh2): a saved
            // application's composer (compose before lift) could be applied
            // to the series exactly as `PLibrary::reduce_tadic` applies its
            // basis rows; refused for now (fail closed).
            if let Some(composer) = composer
                && composer.plan(&keys)?.is_some()
            {
                return Err(error(
                    "the t-adic arithmetic does not compose terminals before a lift",
                ));
            }
            let targets: Vec<i32> = match tadic_targets {
                Some(targets) if targets.len() == keys.len() => targets.to_vec(),
                Some(_) => return Err(error("t-adic targets differ from the live terminals")),
                None => vec![options.order; keys.len()],
            };
            let outputs: Vec<(usize, i32)> =
                slots.iter().copied().zip(targets.iter().copied()).collect();
            let executor = Executor::new(self.common.threads)?;
            let variants = self.tadic_variants.take().unwrap_or_default();
            statistics.tadic_recordings = 1;
            let images = tadic::variant_images(
                &mut trace,
                &outputs,
                &options,
                self.common.seed,
                &variants,
                self.common.max_primes,
                &executor,
                &mut statistics,
            )?;
            statistics.pool_threads = executor.pool_threads();
            (statistics.job_threads, statistics.jobs_on_caller_only) = executor.job_threads();
            return Ok((
                Finished::Tadic(tadic::TadicTerminals {
                    d0: options.d0,
                    terminals: keys,
                    targets,
                    images,
                }),
                statistics,
            ));
        }
        // The caller's plan for the live terminals, if it composes them.
        let planning = Instant::now();
        let plan = match composer {
            Some(composer) => composer.plan(&keys)?,
            None => None,
        };
        let program = match &plan {
            Some(plan) => {
                plan.validate(keys.len())?;
                Some(compose::Program::new(plan, keys.len()))
            }
            None => None,
        };
        let labels = plan.map(|plan| plan.labels);
        if let Some(program) = &program {
            statistics.composed = true;
            statistics.composed_outputs = program.outputs();
            statistics.composition_entries = program.entries;
            statistics.composition_coefficients = program.distinct_coefficients();
            statistics.composition_plan_seconds = planning.elapsed().as_secs_f64();
        }
        // The composed outputs (with the plan's labels) or the nonzero
        // terminals (no plan, or the composed lift fell back).
        let finished = |coefficients: Vec<Coefficient>, labels| match labels {
            Some(labels) => Finished::Composed(ComposedTerminals {
                terminals: keys.clone(),
                labels,
                coefficients,
            }),
            None => Finished::Terminals(
                keys.iter()
                    .cloned()
                    .zip(coefficients)
                    .filter(|(_, coefficient)| !coefficient.is_zero())
                    .collect(),
            ),
        };
        let has_cancellations = trace
            .ops
            .iter()
            .any(|op| matches!(op.tag(), OpTag::Cancel | OpTag::TermCancel));
        if slots.is_empty() && !has_cancellations {
            // Nothing to reconstruct and no erasure to certify.
            let outputs = program.as_ref().map_or(0, compose::Program::outputs);
            return Ok((
                finished(vec![self.context.zero(); outputs], labels),
                statistics,
            ));
        }
        // memlow2 (B), opt-in (RUSTRED_REPLAY_REORDER=on): the sampled
        // replay runs the steps in the order that needs the fewest live
        // slots (same values, less locality); the trace digest above is the
        // recorded program's.
        if matches!(lifter, Lifter::Sampled(_))
            && let Some(found) = reorder::reorder_for_replay(&mut trace)?
        {
            #[cfg(debug_assertions)]
            if let Err(violation) = trace.slot_discipline(&slots) {
                panic!("reordered trace slot discipline violated: {violation}");
            }
            if replay::progress_enabled() {
                let candidates: Vec<String> = found
                    .candidates
                    .iter()
                    .map(|(policy, peak)| format!("{} {peak}", policy.name()))
                    .collect();
                eprintln!(
                    "rustred replay: step order {} ({} steps, {} key instances; peak live slots: recorded {}, {}); \
                     slots {} -> {}, {:.1} s",
                    found
                        .chosen
                        .map_or("recorded (kept)", reorder::Policy::name),
                    found.steps,
                    found.instances,
                    found.recorded,
                    candidates.join(", "),
                    found.slots_before,
                    found.slots_after,
                    found.seconds
                );
            }
        }
        // memlow3: the bound on the sampled replay's points in flight.
        let replay_bound = match lifter {
            Lifter::Sampled(options) => {
                let point_bytes = replay::point_bytes(&trace);
                // The bounds in force (a bad process default was already
                // refused when the request started: ModularCommon::validate).
                let in_force = self.common.replay_bounds().map_err(error)?;
                // A verification prime replays its points in one batch: the
                // bound is at least that batch.
                let bound = self
                    .common
                    .replay_points_bound(point_bytes)
                    .map_err(error)?
                    .map(|bound| bound.max(options.verification_points));
                statistics.replay_point_bytes = point_bytes;
                statistics.replay_points_bound = bound.unwrap_or(0);
                if let Some(bound) = bound {
                    eprintln!(
                        "rustred replay: at most {bound} points in flight ({:.3} GiB per point: \
                         {} slots, {} terminal slots, {} window rows of {} polynomials; \
                         replay_points {}, replay_memory_mb {}{}), {} threads",
                        point_bytes as f64 / f64::from(1u32 << 30),
                        trace.slots,
                        trace.terminal_slots,
                        trace.window().row_count(),
                        trace.polynomials.len(),
                        in_force.0,
                        in_force.1,
                        if in_force == (self.common.replay_points, self.common.replay_memory_mb) {
                            ""
                        } else {
                            " (process default from RUSTRED_REPLAY_POINTS / RUSTRED_REPLAY_MEMORY_GB)"
                        },
                        self.common.threads,
                    );
                }
                bound
            }
            _ => {
                // SF-6: a bound set for a request whose lift is not the sampled
                // replay (a polynomial lift that never switches) does not
                // apply: say so (once per process) instead of nothing.
                let (points, memory_mb) = self.common.replay_bounds().map_err(error)?;
                if points > 0 || memory_mb > 0 {
                    static SAID: std::sync::Once = std::sync::Once::new();
                    SAID.call_once(|| {
                        eprintln!(
                            "rustred replay: the replay bound (replay_points {points}, replay_memory_mb {memory_mb}) \
                             does not apply here: this lift is not the sampled replay"
                        )
                    });
                }
                None
            }
        };
        // A sampled shard (`RUSTRED_SAMPLED_SHARD=k/N`, off by default) replays
        // and stores its share of the primes and never lifts (`sampled::Shard`).
        let shard = sampled::shard_setting().map_err(error)?;
        // replay-io-simd-u32 Option E: a prime-1 point shard (off by default).
        let prime1 = sampled::prime1_shard_setting().map_err(error)?;
        let executor = Executor::new(self.common.threads)?;
        let lift_with =
            |program: Option<&compose::Program>, statistics: &mut ModularStatistics| match lifter {
                Lifter::Sampled(options) => {
                    // Resumable replay: a point store bound to the final saved
                    // state of this request (its own digest), the seed and the
                    // lift (composed or raw: review W7).
                    let store = match &point_store_dir {
                        Some(dir) => {
                            let state = std::fs::read(dir.join("state.bin"))
                                .map_err(|e| error(format!("sample store binding: {e}")))?;
                            let own = &state[state.len().saturating_sub(32)..];
                            let seed = self.common.seed;
                            let composed = program.is_some();
                            Some(sampled::PointStore::open(
                                dir,
                                sampled::store_binding(own, seed, composed),
                                Some(sampled::store_binding(own, seed, !composed)),
                            )?)
                        }
                        None => None,
                    };
                    let mut source = SampledSource::new(
                        &trace,
                        &slots,
                        options,
                        self.common.seed,
                        program,
                        store,
                        replay_bound,
                    );
                    if let Some(shard) = &shard {
                        return Err(source.shard(
                            shard,
                            self.common.max_primes,
                            &executor,
                            statistics,
                        ));
                    }
                    if let Some(prime1) = &prime1 {
                        return Err(source.prime1_shard(prime1, &executor, statistics));
                    }
                    let lifted = lift::lift(
                        &mut source,
                        &self.context,
                        &self.common,
                        &executor,
                        statistics,
                    );
                    // The structure is fixed by this recording.
                    if let Ok(lifted) = &lifted {
                        debug_assert!(std::sync::Arc::ptr_eq(
                            &lifted.structure,
                            source.structure()
                        ));
                    }
                    lifted
                }
                Lifter::Polynomial(options) => {
                    if shard.is_some() || prime1.is_some() {
                        return Err(error(
                            "sampled shard refused: RUSTRED_SAMPLED_SHARD applies to the sampled \
                             replay only, and this request's lift is the polynomial one",
                        ));
                    }
                    let options = match super::modular_lanes_environment() {
                        Some(lanes) => PolynomialOptions { lanes, ..options },
                        None => options,
                    };
                    let mut source = PolynomialSource::new(
                        &trace,
                        &slots,
                        &basis,
                        options,
                        program,
                        self.common.seed,
                        self.modular_round,
                        self.par_replay,
                    );
                    let lifted = lift::lift(
                        &mut source,
                        &self.context,
                        &self.common,
                        &executor,
                        statistics,
                    );
                    if let Ok(lifted) = &lifted {
                        debug_assert!(std::sync::Arc::ptr_eq(
                            &lifted.structure,
                            source.structure()
                        ));
                    }
                    lifted
                }
                // Returned before any lift (above).
                Lifter::Tadic(_) => Err(error("the t-adic arithmetic is never lifted")),
            };
        let attempt = Instant::now();
        let before = program.is_some().then(|| statistics.clone());
        let mut lifted = crate::prof_wrap!(FinLift, lift_with(program.as_ref(), &mut statistics));
        let mut labels = labels;
        // A composed lift that fails closed (its prime or point budget, or
        // any other `ModularWeights` failure) lifts the raw terminals once
        // instead: the outputs can be more complex than the terminals, and the
        // caller then substitutes the terminals exactly (the historical path).
        // Other errors (limits, cancellation, ...) are returned as they are.
        // A shard's end (or refusal) is returned as it is: no raw lift after it.
        let failed = match (&lifted, &before) {
            (Err(ReductionError::ModularWeights { detail }), Some(_)) if shard.is_none() => {
                Some(detail.clone())
            }
            _ => None,
        };
        if let (Some(detail), Some(before)) = (failed, before) {
            let seconds = attempt.elapsed().as_secs_f64();
            if statistics_requested() {
                report_line(&format!(
                    "{{\"stage\":\"composition_fallback\",\"seconds\":{seconds:.6},\"error\":\"{}\"}}",
                    json_escape(&detail)
                ));
            }
            statistics = before;
            statistics.composed = false;
            statistics.composition_fallback = true;
            statistics.composition_fallback_seconds = seconds;
            labels = None;
            lifted = lift_with(None, &mut statistics);
        }
        statistics.pool_threads = executor.pool_threads();
        (statistics.job_threads, statistics.jobs_on_caller_only) = executor.job_threads();
        if super::parstats::enabled() {
            super::parstats::write(&format!(
                "{{\"stage\":\"finish\",\"threads\":{},\"record_seconds\":{:.6},\
                 \"finish_seconds\":{:.6},\"prepare_seconds\":{:.6},\"factor_seconds\":{:.6},\
                 \"replay_seconds\":{:.6},\"replay_cpu_seconds\":{:.6},\"lift_seconds\":{:.6},\
                 \"passes\":{},\"lanes_replayed\":{},\"ops\":{}}}",
                self.common.threads,
                record_seconds,
                prepare.elapsed().as_secs_f64(),
                statistics.prepare_seconds,
                statistics.factor_seconds,
                statistics.replay_seconds,
                statistics.replay_cpu_seconds,
                statistics.lift_seconds,
                statistics.passes,
                statistics.lanes_replayed,
                statistics.ops,
            ));
        }
        let coefficients = lifted?.coefficients;
        Ok((finished(coefficients, labels), statistics))
    }
}

/// Deterministic primes and points of the modular arithmetics, so that tests
/// can place unusable primes and bad points inside a full lift.
#[cfg(test)]
pub(crate) mod test_hooks {
    /// memlow2: the shared tables this thread creates spill their values
    /// above `threshold` heap bytes into `dir` (`None`: as the environment
    /// says).
    pub(crate) fn set_shared_spill(spill: Option<std::path::PathBuf>) {
        super::shared_spill::TEST_SPILL.with(|t| *t.borrow_mut() = spill);
    }

    /// memlow2: values written to the shared spills of this process.
    pub(crate) fn shared_spill_written() -> u64 {
        super::shared_spill::TEST_WRITTEN.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// replay-recon-opt: `RUSTRED_SAMPLED_KNOWN_DENOMINATOR` (S1),
    /// `RUSTRED_SAMPLED_FREEZE_COEFFS` (T3) and `RUSTRED_LIFT_EARLY_VERIFY`
    /// (T2) of the sampled replays and lifts made on this thread (`None`: as
    /// the environment says).
    pub(crate) fn set_recon_switches(
        known: Option<&'static str>,
        freeze: Option<&'static str>,
        early: Option<&'static str>,
    ) {
        super::sampled::KNOWN_TEST.with(|v| v.set(known));
        super::sampled::FREEZE_TEST.with(|v| v.set(freeze));
        super::lift::EARLY_VERIFY_TEST.with(|v| v.set(early));
    }

    /// replay-recon-opt: denominators kept (S1), frozen outputs used and
    /// refuted (T3) by the sampled replays of this thread since the last call.
    pub(crate) fn take_recon_counts() -> (usize, usize, usize) {
        super::sampled::RECON_COUNTS_TEST.with(|c| c.replace((0, 0, 0)))
    }

    /// sym-c140553d-recon Option B: `RUSTRED_SAMPLED_FACTOR_REST` of the
    /// sampled replays made on this thread (`None`: as the environment says).
    pub(crate) fn set_factor_rest(value: Option<&'static str>) {
        super::sampled::FACTOR_REST_TEST.with(|v| v.set(value));
    }

    /// sym-c140553d-recon Option B: learned factors used and refuted
    /// (output-primes) by the sampled replays of this thread since the last
    /// call.
    pub(crate) fn take_factor_counts() -> (usize, usize) {
        super::sampled::FACTOR_COUNTS_TEST.with(|c| c.replace((0, 0)))
    }

    /// sym-5a9c-b4b5: of those, B4's frozen solves holding reused values and
    /// B5's shifted solves, used and refuted (output-primes), since the last
    /// call.
    pub(crate) fn take_reuse_counts() -> ((usize, usize), (usize, usize)) {
        (
            super::sampled::REUSE_SOURCE_COUNTS_TEST.with(|c| c.replace((0, 0))),
            super::sampled::TAYLOR_SOURCE_COUNTS_TEST.with(|c| c.replace((0, 0))),
        )
    }

    /// The first `count` reconstruction primes of a lift with `seed`.
    pub(crate) fn lift_primes(seed: u64, count: usize) -> Vec<u64> {
        super::lift::first_primes(seed, false, count)
    }

    /// The first `count` verification primes of a lift with `seed`.
    pub(crate) fn verification_primes(seed: u64, count: usize) -> Vec<u64> {
        super::lift::first_primes(seed, true, count)
    }

    /// The first `count` reconstruction sample points `ModularSampled` draws
    /// at `prime`.
    pub(crate) fn sample_points(seed: u64, prime: u64, count: usize) -> Vec<u64> {
        super::sampled::first_points(seed, prime, count)
    }

    /// The first `count` points a `ModularPolynomial` composition draws at
    /// `prime`.
    pub(crate) fn composition_points(seed: u64, prime: u64, count: usize) -> Vec<u64> {
        super::compose::first_compose_points(seed, prime, count)
    }
}

/// Result of [`ModularRecorder::finish`].
pub(crate) enum Finished {
    /// The nonzero terminal coefficients.
    Terminals(BTreeMap<IntegralKey, Coefficient>),
    /// The composed outputs of the caller's plan.
    Composed(ComposedTerminals),
    /// helper-vh2: the series of the live terminals (`Tadic`).
    Tadic(tadic::TadicTerminals),
}

/// pbatch1 R1: one channel's result of [`ModularRecorder::finish_channels`]:
/// the caller's echo (carried with the result), the replay's result and
/// statistics, and the wall seconds of its slice, compaction and replay.
pub(crate) struct ChannelFinished {
    pub echo: [u8; 32],
    pub finished: Finished,
    pub statistics: ModularStatistics,
    pub seconds: f64,
}

/// fwd-opt: the probe values of one weight or coefficient (layered mode).
pub(crate) type Probe = [Fe; PROBES];

/// fwd-opt: the probe field, for zero decisions taken off the recorder
/// (layered mode: shard-wise merges on the workers).
#[derive(Clone)]
pub(crate) struct ProbeField(Zp64);

impl ProbeField {
    /// `weight * coefficient`, probe by probe.
    #[inline]
    pub(crate) fn scale(&self, weight: &Probe, coefficient: &Probe) -> Probe {
        std::array::from_fn(|i| self.0.mul(&weight[i], &coefficient[i]))
    }

    /// `existing += added`; whether every probe of the sum is zero (the
    /// recorder's `merge` decision).
    #[inline]
    pub(crate) fn add_is_zero(&self, existing: &mut Probe, added: &Probe) -> bool {
        for (value, added) in existing.iter_mut().zip(added) {
            *value = self.0.add(&*value, added);
        }
        existing.iter().all(|value| self.0.is_zero(value))
    }
}

impl ModularWeight {
    /// fwd-opt: a weight held in `slot` with probe values `probe` (layered
    /// mode: slots are numbered by the layered frontier's shards).
    pub(crate) fn layered(slot: u32, probe: Probe) -> Self {
        Self { slot, probe }
    }

    pub(crate) fn slot(&self) -> u32 {
        self.slot
    }

    pub(crate) fn probe(&self) -> &Probe {
        &self.probe
    }

    pub(crate) fn probe_mut(&mut self) -> &mut Probe {
        &mut self.probe
    }
}

impl ModularRecorder {
    /// fwd-opt: the probe field of this recorder.
    pub(crate) fn probe_field(&self) -> ProbeField {
        ProbeField(self.probe_field.clone())
    }

    /// fwd-opt: frontier slots `0..slots` may be live (layered mode).
    pub(crate) fn layered_slots(&mut self, slots: u32) {
        self.next_slot = self.next_slot.max(slots);
    }

    /// fwd-opt: terminal accumulators `0..slots` were used (layered mode).
    pub(crate) fn layered_terminal_slots(&mut self, slots: u32) {
        self.terminal_slots = self.terminal_slots.max(slots);
    }

    /// fwd-opt: `len` more ops (placeholders), to be written by the caller.
    pub(super) fn layered_append(&mut self, len: usize) -> &mut [Op] {
        assert!(
            self.spill.is_none(),
            "layered mode does not spill its trace"
        );
        let start = self.ops.len();
        self.ops.resize(start + len, Op::bare(OpTag::Pop, 0));
        &mut self.ops[start..]
    }

    /// fwd-opt: number the raw shared-table ids of `ops[from..]` in sequence
    /// order (first occurrence), as `scale_interned` numbers them inline.
    pub(super) fn layered_map_refs(&mut self, from: usize) -> Result<(), ReductionError> {
        let mut ops = std::mem::take(&mut self.ops);
        let result = (|| {
            for op in &mut ops[from..] {
                if matches!(
                    op.tag(),
                    OpTag::Init | OpTag::New | OpTag::Add | OpTag::TermNew | OpTag::TermAdd
                ) {
                    let reference = self.intern_id(op.layered_raw())?;
                    op.bind_layered(reference);
                }
            }
            Ok(())
        })();
        self.ops = ops;
        result
    }
}

/// par-merge (`journal.rs`): the recorder driven by merge decisions taken
/// off it, in the sequential order. Each method makes exactly the slot,
/// interning and op moves of the `OrderedWeights` call it names (the caller
/// took the probe decisions with [`ProbeField`] on the same values), so the
/// trace, the coefficient tables and the counters are those of the
/// sequential scheduler.
impl ModularRecorder {
    /// `scale_interned` of a shared-table id: its reference, numbered at its
    /// first occurrence in the sequence (validation errors surface here).
    pub(super) fn journal_ref(&mut self, id: u32) -> Result<CoefRef, ReductionError> {
        self.intern_id(id)
    }

    /// `insert` of a nonzero contribution: a `New` op in a fresh slot.
    pub(super) fn journal_new(&mut self, reference: CoefRef) -> Result<u32, ReductionError> {
        let slot = self.allocate()?;
        self.ops.push(Op::new(OpTag::New, slot, reference));
        Ok(slot)
    }

    /// `merge` into the weight held in `slot`: an `Add` op.
    pub(super) fn journal_add(&mut self, slot: u32, reference: CoefRef) {
        self.ops.push(Op::new(OpTag::Add, slot, reference));
    }

    /// `cancel` of the weight held in `slot`: a `Cancel` op, the slot freed.
    pub(super) fn journal_cancel(&mut self, slot: u32) {
        self.ops
            .push(Op::new(OpTag::Cancel, slot, CoefRef(CONSTANT_FLAG)));
        self.free_slots.push(slot);
    }
}

impl ModularRecorder {
    /// rr-frontier diagnostics: the resident tables of the forward pass
    /// (trace ops, interned exact coefficients, probes, slots).
    pub(crate) fn memstats(&self) -> serde_json::Value {
        use super::memstats::block;
        use std::mem::size_of;
        let (entries_heap, entries_spilled, entries_spill_bytes) = self.entries.census();
        serde_json::json!({
            "ops": self.ops.len(),
            "ops_capacity": self.ops.capacity(),
            "op_size": size_of::<Op>(),
            "ops_bytes": block(self.ops.as_ptr(), self.ops.capacity()),
            "entries": self.entries.len(),
            "entries_vec_bytes": self.entries.vec_bytes(),
            "entries_spilled": entries_spilled,
            "entries_spill_bytes": entries_spill_bytes,
            "entries_heap_bytes": entries_heap,
            "entries_clone_bytes": 0,
            "entry_refs_bytes": block(self.entry_refs.as_ptr(), self.entry_refs.capacity()),
            "entry_hashes_bytes": block(self.entry_hashes.as_ptr(), self.entry_hashes.capacity()),
            "table_capacity": self.table.capacity(),
            "constant_probe_bytes": block(self.constant_probe.as_ptr(), self.constant_probe.capacity()),
            "polynomial_probe_bytes": block(self.polynomial_probe.as_ptr(), self.polynomial_probe.capacity()),
            "free_slots": self.free_slots.len(),
            "free_slots_bytes": block(self.free_slots.as_ptr(), self.free_slots.capacity()),
            "next_slot": self.next_slot,
            "terminal_slots": self.terminal_slots,
            "weight_size": size_of::<ModularWeight>(),
        })
    }
}

impl OrderedWeights for ModularRecorder {
    type Weight = ModularWeight;
    type Contribution = ModularContribution;
    type Probe = [Fe; PROBES];

    fn memstats(&self) -> serde_json::Value {
        ModularRecorder::memstats(self)
    }

    fn admit(&mut self, coefficient: Coefficient) -> Result<ModularWeight, ReductionError> {
        let reference = if self.multi_inputs.is_some() {
            // vk5l-physrun channel replay: an unshared polynomial entry.
            self.context
                .validate_with_limits(&coefficient, self.limits)
                .map_err(ReductionError::from)?;
            let values = match self.multi_probes.pop_front() {
                Some(values) => values,
                None => self.evaluate_probe(&DenseRational::from_coefficient(&coefficient))?,
            };
            self.polynomial_probe.push(values);
            let reference = CoefRef(self.polynomial_count);
            self.polynomial_count += 1;
            if self.polynomial_count >= COEFFICIENT_INDEX_LIMIT {
                return Err(coefficient_limit_error("polynomial"));
            }
            let index = u32::try_from(self.entries.len())
                .map_err(|_| error("too many distinct coefficients"))?;
            self.entries.push(&coefficient)?;
            self.entry_refs.push(reference);
            self.entry_hashes.push(0);
            if let Some(inputs) = &mut self.multi_inputs {
                inputs.push(index);
            }
            reference
        } else {
            self.intern(&coefficient)?
        };
        let slot = self.allocate()?;
        self.ops.push(Op::new(OpTag::Init, slot, reference));
        Ok(ModularWeight {
            slot,
            probe: self.probe(reference),
        })
    }

    fn begin_step(&mut self, weight: &ModularWeight) -> Result<(), ReductionError> {
        if self.ops.len() >= spill::block_ops()
            && let Some(spill) = &self.spill
        {
            spill
                .lock()
                .map_err(|_| error("trace spill poisoned"))?
                .flush(&mut self.ops)?;
        }
        self.ops
            .push(Op::new(OpTag::Pop, weight.slot, CoefRef(CONSTANT_FLAG)));
        self.guard_pops += 1;
        Ok(())
    }

    fn logs_step_guards(&self) -> bool {
        self.guard_log.is_some()
    }

    fn note_step_guards(&mut self, guards: &[usize]) {
        if let Some(log) = &mut self.guard_log {
            for &guard in guards {
                // A request of 2^32 pops or guards does not fit the log: it
                // is refused at the channel's end (`finish_channels`).
                log.push((
                    u32::try_from(self.guard_pops).unwrap_or(u32::MAX),
                    u32::try_from(guard).unwrap_or(u32::MAX),
                ));
            }
        }
    }

    fn phase_started(&mut self, phase: usize) {
        // A restore inside a phase (saved mid-phase) starts the same phase
        // again: its start was recorded already (diagnostics only).
        if self
            .phase_starts
            .last()
            .is_some_and(|&(last, _)| last == phase)
        {
            return;
        }
        let count = self.op_count();
        self.phase_starts.push((phase, count));
    }

    fn end_step(&mut self, weight: ModularWeight) {
        self.free_slots.push(weight.slot);
    }

    fn scale(
        &mut self,
        weight: &ModularWeight,
        coefficient: &Coefficient,
    ) -> Result<ModularContribution, ReductionError> {
        let zero = coefficient.is_zero();
        let reference = self.intern(coefficient)?;
        Ok(ModularContribution {
            coefficient: reference,
            probe: self.scaled(weight, reference),
            zero,
        })
    }

    fn scale_hashed(
        &mut self,
        weight: &ModularWeight,
        coefficient: &Coefficient,
        hash: Option<u64>,
    ) -> Result<ModularContribution, ReductionError> {
        let Some(hash) = hash else {
            return self.scale(weight, coefficient);
        };
        let zero = coefficient.is_zero();
        let reference = self.intern_hashed(coefficient, hash)?;
        Ok(ModularContribution {
            coefficient: reference,
            probe: self.scaled(weight, reference),
            zero,
        })
    }

    fn scale_interned(
        &mut self,
        weight: &ModularWeight,
        coefficient: &Coefficient,
        hash: Option<u64>,
        id: Option<(u32, bool)>,
    ) -> Result<ModularContribution, ReductionError> {
        let Some((id, zero)) = id.filter(|_| self.shared.is_some()) else {
            return self.scale_hashed(weight, coefficient, hash);
        };
        let reference = self.intern_id(id)?;
        Ok(ModularContribution {
            coefficient: reference,
            probe: self.scaled(weight, reference),
            zero,
        })
    }

    fn takes_light(&self) -> bool {
        true
    }

    fn release_handles(&mut self) -> usize {
        let n = self.handles.len();
        self.handles = Default::default();
        n
    }

    fn scale_handle(
        &mut self,
        weight: &ModularWeight,
        handle: u64,
        value: &mut dyn FnMut() -> Option<Coefficient>,
    ) -> Result<ModularContribution, ReductionError> {
        let (reference, zero) = match self.handles.get(&handle) {
            Some(&found) => {
                self.lookups += 1;
                found
            }
            None => {
                let coefficient =
                    value().ok_or_else(|| error("a light handle names no coefficient"))?;
                let found = (self.intern(&coefficient)?, coefficient.is_zero());
                self.handles.insert(handle, found);
                found
            }
        };
        Ok(ModularContribution {
            coefficient: reference,
            probe: self.scaled(weight, reference),
            zero,
        })
    }

    fn resume_bind(
        &mut self,
        dir: &std::path::Path,
        resume: Option<(u64, Option<[u8; 32]>)>,
    ) -> Result<bool, ReductionError> {
        // 4A: the prestage table (`shared`, > 1 thread) is only a cache of
        // the workers; the recorder still interns every coefficient into its
        // own table in the sequential order, and that table is the state.
        // After a restore the table starts empty and its ids resolve through
        // the restored entries to the same references.
        if self.multi_inputs.is_some() || !self.ops.is_empty() {
            return Ok(false);
        }
        self.spill = Some(std::sync::Arc::new(std::sync::Mutex::new(
            spill::Spill::at(dir, resume)?,
        )));
        self.entries.enable_spill(dir, self.context.zero());
        // memlow2: the shared table's values in the resume directory too.
        if let Some(shared) = &self.shared {
            shared.values.spill_to(dir);
        }
        Ok(true)
    }

    fn resume_wide_slots(&self) -> bool {
        // Slots at or above 2^SLOT_BITS use the high-bit field (29 in
        // production; 12 in unit tests, so their larger walks write it).
        u64::from(self.next_slot) > 1u64 << SLOT_BITS
    }

    fn resume_identity(&self, out: &mut Vec<u8>) {
        // walk-resume-a: the probe prime and points are drawn from the seed,
        // and a state's probe values are read in that field: a state saved
        // with another seed is refused by the identity. The default seed adds
        // nothing, so the identity (and every state) of a default run is
        // unchanged; every other seed makes it differ from the default's and
        // from any other seed's.
        if self.common.seed != ModularCommon::default().seed {
            out.extend_from_slice(b"rustred.resume-probe-seed");
            out.extend_from_slice(&self.common.seed.to_le_bytes());
        }
    }

    fn resume_save(&mut self, w: &mut super::resume::StateWriter) -> Result<(), ReductionError> {
        let spill = self
            .spill
            .as_ref()
            .ok_or_else(|| error("resume state without a spill file"))?;
        let mut spill = spill.lock().map_err(|_| error("trace spill poisoned"))?;
        spill.flush(&mut self.ops)?;
        spill.sync()?;
        w.varint(spill.flushed as u64);
        // format v2: the digest of the trace prefix this state covers
        let digest = spill
            .digest()
            .ok_or_else(|| error("resume state without a trace digest"))?;
        w.raw(&digest);
        drop(spill);
        w.len(self.entries.len());
        for (index, reference) in self.entry_refs.iter().enumerate() {
            let coefficient = &*self.entries.get(index)?;
            super::resume::put_coefficient(w, coefficient);
            w.varint(u64::from(reference.0));
            w.drain();
        }
        w.len(self.constant_probe.len());
        for value in &self.constant_probe {
            w.varint(self.probe_field.from_element(value));
            w.drain();
        }
        w.len(self.polynomial_probe.len());
        for values in &self.polynomial_probe {
            for value in values {
                w.varint(self.probe_field.from_element(value));
            }
            w.drain();
        }
        w.varint(u64::from(self.constant_count));
        w.varint(u64::from(self.polynomial_count));
        w.len(self.free_slots.len());
        for slot in &self.free_slots {
            w.varint(u64::from(*slot));
            w.drain();
        }
        w.varint(u64::from(self.next_slot));
        w.varint(u64::from(self.terminal_slots));
        w.len(self.phase_starts.len());
        for (phase, start) in &self.phase_starts {
            w.varint(*phase as u64);
            w.varint(*start as u64);
            w.drain();
        }
        w.varint(self.lookups as u64);
        Ok(())
    }

    fn resume_load(
        &mut self,
        r: &mut super::resume::StateReader,
        digest: bool,
    ) -> Result<(), ReductionError> {
        let e = |m: String| error(format!("resume state: {m}"));
        let _ops = r.item(|r| r.varint()).map_err(e)?;
        if digest {
            r.item(|r| r.take(32).map(|_| ())).map_err(e)?;
        }
        let template = self.context.zero();
        let n = r.item(|r| r.len(usize::MAX)).map_err(e)?;
        // the dictionary is empty here (bound before the load; a spill
        // enabled at bind is rebuilt from the state's entries)
        self.entry_refs = Vec::with_capacity(n);
        self.entry_hashes = Vec::with_capacity(n);
        self.table = HashTable::new();
        for index in 0..n {
            let (coefficient, reference) = r
                .item(|r| {
                    let coefficient = super::resume::get_coefficient(r, &template)?;
                    Ok((coefficient, CoefRef(resume_reference(r.varint()?)?)))
                })
                .map_err(e)?;
            let hash = FxBuild.hash_one(&coefficient);
            self.entries.push(&coefficient)?;
            self.entry_refs.push(reference);
            self.entry_hashes.push(hash);
            let hashes = &self.entry_hashes;
            self.table
                .insert_unique(hash, index as u32, |&i| hashes[i as usize]);
        }
        let n = r.item(|r| r.len(usize::MAX)).map_err(e)?;
        self.constant_probe = (0..n)
            .map(|_| r.item(|r| r.varint().map(|v| self.probe_field.to_element(v))))
            .collect::<Result<_, _>>()
            .map_err(e)?;
        let n = r.item(|r| r.len(usize::MAX)).map_err(e)?;
        let mut probes = Vec::with_capacity(n);
        for _ in 0..n {
            let values = r
                .item(|r| {
                    let mut values = [self.probe_field.zero(); PROBES];
                    for value in &mut values {
                        *value = self.probe_field.to_element(r.varint()?);
                    }
                    Ok(values)
                })
                .map_err(e)?;
            probes.push(values);
        }
        self.polynomial_probe = probes;
        self.constant_count = r
            .item(|r| {
                resume_u32(
                    r.varint()?,
                    COEFFICIENT_INDEX_LIMIT - 1,
                    "constant coefficients",
                )
            })
            .map_err(e)?;
        self.polynomial_count = r
            .item(|r| {
                resume_u32(
                    r.varint()?,
                    COEFFICIENT_INDEX_LIMIT - 1,
                    "polynomial coefficients",
                )
            })
            .map_err(e)?;
        let n = r.item(|r| r.len(usize::MAX)).map_err(e)?;
        self.free_slots = (0..n)
            .map(|_| r.item(|r| resume_u32(r.varint()?, SLOT_LIMIT - 1, "a free slot")))
            .collect::<Result<_, _>>()
            .map_err(e)?;
        self.next_slot = r
            .item(|r| resume_u32(r.varint()?, SLOT_LIMIT, "live slots"))
            .map_err(e)?;
        self.terminal_slots = r
            .item(|r| resume_u32(r.varint()?, SLOT_LIMIT, "terminal accumulators"))
            .map_err(e)?;
        let n = r.item(|r| r.len(usize::MAX)).map_err(e)?;
        self.phase_starts = (0..n)
            .map(|_| r.item(|r| Ok((r.varint()? as usize, r.varint()? as usize))))
            .collect::<Result<_, String>>()
            .map_err(e)?;
        self.lookups = r.item(|r| r.varint()).map_err(e)? as usize;
        Ok(())
    }

    fn resume_put_weight(&self, weight: &ModularWeight, w: &mut super::step_cache::codec::Writer) {
        w.varint(u64::from(weight.slot));
        for value in &weight.probe {
            w.varint(self.probe_field.from_element(value));
        }
    }

    fn resume_get_weight(
        &self,
        r: &mut super::step_cache::codec::Reader<'_>,
    ) -> Result<ModularWeight, ReductionError> {
        let e = |m: String| error(format!("resume state: {m}"));
        let slot =
            resume_u32(r.varint().map_err(e)?, SLOT_LIMIT - 1, "a weight's slot").map_err(e)?;
        let mut probe = [self.probe_field.zero(); PROBES];
        for value in &mut probe {
            *value = self.probe_field.to_element(r.varint().map_err(e)?);
        }
        Ok(ModularWeight { slot, probe })
    }

    fn contribution_is_zero(&self, contribution: &ModularContribution) -> bool {
        // Frontier weights are nonzero; the product is zero exactly when the
        // exact step coefficient is.
        contribution.zero
    }

    fn insert(
        &mut self,
        contribution: ModularContribution,
    ) -> Result<ModularWeight, ReductionError> {
        let slot = self.allocate()?;
        self.ops
            .push(Op::new(OpTag::New, slot, contribution.coefficient));
        Ok(ModularWeight {
            slot,
            probe: contribution.probe,
        })
    }

    fn merge(
        &mut self,
        existing: &mut ModularWeight,
        contribution: ModularContribution,
    ) -> Result<bool, ReductionError> {
        self.ops
            .push(Op::new(OpTag::Add, existing.slot, contribution.coefficient));
        Ok(self.add_probe(existing, &contribution))
    }

    fn cancel(&mut self, removed: ModularWeight) -> Result<(), ReductionError> {
        self.ops
            .push(Op::new(OpTag::Cancel, removed.slot, CoefRef(CONSTANT_FLAG)));
        self.free_slots.push(removed.slot);
        Ok(())
    }

    fn insert_terminal(
        &mut self,
        contribution: ModularContribution,
    ) -> Result<ModularWeight, ReductionError> {
        let slot = self.terminal_slots;
        if slot >= SLOT_LIMIT {
            return Err(error(format!(
                "too many terminal accumulators (at most {})",
                SLOT_LIMIT - 1
            )));
        }
        self.terminal_slots += 1;
        self.ops
            .push(Op::new(OpTag::TermNew, slot, contribution.coefficient));
        Ok(ModularWeight {
            slot,
            probe: contribution.probe,
        })
    }

    fn merge_terminal(
        &mut self,
        existing: &mut ModularWeight,
        contribution: ModularContribution,
    ) -> Result<bool, ReductionError> {
        self.ops.push(Op::new(
            OpTag::TermAdd,
            existing.slot,
            contribution.coefficient,
        ));
        Ok(self.add_probe(existing, &contribution))
    }

    fn cancel_terminal(&mut self, removed: ModularWeight) -> Result<(), ReductionError> {
        self.ops.push(Op::new(
            OpTag::TermCancel,
            removed.slot,
            CoefRef(CONSTANT_FLAG),
        ));
        Ok(())
    }

    fn monomials(&self, _: &ModularWeight) -> Result<usize, ReductionError> {
        Ok(1)
    }

    /// Recorded weights are finite-field images, never exact values.
    fn exact(_: &ModularWeight) -> Option<&Coefficient> {
        None
    }

    fn tail_checkpoint(&self) -> Option<usize> {
        // A spilled trace is not rewritten (tail rewrites refuse it below).
        Some(self.op_count())
    }

    fn tail_probe(&self, weight: &ModularWeight) -> Option<[Fe; PROBES]> {
        Some(weight.probe)
    }

    fn tail_probe_coefficient(
        &self,
        coefficient: &Coefficient,
    ) -> Result<[Fe; PROBES], ReductionError> {
        self.context
            .validate_with_limits(coefficient, self.limits)
            .map_err(ReductionError::from)?;
        self.evaluate_probe(&DenseRational::from_coefficient(coefficient))
    }

    fn tail_probe_add_product(
        &self,
        accumulator: &mut Option<[Fe; PROBES]>,
        a: &[Fe; PROBES],
        b: &[Fe; PROBES],
    ) {
        let field = &self.probe_field;
        let product: [Fe; PROBES] = std::array::from_fn(|i| field.mul(&a[i], &b[i]));
        match accumulator {
            None => *accumulator = Some(product),
            Some(sum) => {
                for (value, added) in sum.iter_mut().zip(product) {
                    *value = field.add(&*value, &added);
                }
            }
        }
    }

    fn tail_probe_is_zero(&self, probe: &[Fe; PROBES]) -> bool {
        probe.iter().all(|value| self.probe_field.is_zero(value))
    }

    fn tail_slot(weight: &ModularWeight) -> Option<u32> {
        Some(weight.slot)
    }

    /// Truncate the trace to `rewrite.ops` and append `T += sum_K w(K) u(K)`
    /// for the entries `(slot of w(K), u(K))`, grouped so that almost every
    /// recorded product has a constant coefficient: with `u(K) = N_K / D_K`
    /// and `N_K = sum_j n_{K,j} d^j`,
    ///
    /// `sum_K w(K) u(K) = sum_{D,j} (d^j / D) * S_{D,j}`,
    /// `S_{D,j} = sum_{K: D_K = D} n_{K,j} w(K)`,
    ///
    /// an exact identity. Each `S_{D,j}` accumulates in a fresh slot (never a
    /// slot of the truncated program), then one product per `(D, j)` enters
    /// the terminal's accumulator (the one live at the checkpoint, else a new
    /// one). `keep` is the forward decision on the terminal: kept, `terminal`
    /// points at the accumulator (a new weight carries `probe`); erased, the
    /// accumulator is recorded as erased, which every replay verifies.
    fn rewrite_tail(
        &mut self,
        rewrite: super::TailRewrite<'_>,
        terminal: &mut Option<ModularWeight>,
        probe: Option<[Fe; PROBES]>,
    ) -> Result<super::TailRewriteReport, ReductionError> {
        // opcount1 (review SF-2): the step guard log of a channel recording
        // (per-channel conditions) indexes the recorded Pops; a rewritten tail
        // replaces Pops and pushes new ones, so the logged guards would attach
        // to the wrong steps. Refused: the caller then reduces the channels one
        // by one.
        if self.guard_log.is_some() {
            return Err(error(
                "a tail rewrite of a channel recording with per-channel conditions (the step guard log \
                 indexes the replaced Pops)",
            ));
        }
        // A spilled trace is rewritten only after its last flushed op.
        let flushed = self.op_count() - self.ops.len();
        if rewrite.ops < flushed {
            return Err(error(
                "tail rewrites below the spilled part of a trace are not supported",
            ));
        }
        if rewrite.ops > self.op_count() {
            return Err(error("tail checkpoint beyond the recorded trace"));
        }
        self.ops.truncate(rewrite.ops - flushed);
        // Phase markers (replay diagnostics) of the replaced program go with
        // it: the rewritten products count for the phase the tail starts in.
        self.phase_starts.retain(|&(_, start)| start <= rewrite.ops);
        let mut groups: std::collections::HashMap<crate::algebra::CoefficientPolynomial, usize> =
            std::collections::HashMap::new();
        let mut denominators = Vec::new();
        // (group, exponents) -> index into `basis`
        let mut index: std::collections::HashMap<(usize, Vec<u16>), usize> =
            std::collections::HashMap::new();
        let mut basis: Vec<(usize, Vec<u16>, u32)> = Vec::new();
        let mut pending = Vec::new();
        for &(slot, value) in rewrite.entries {
            if value.is_zero() {
                continue;
            }
            let next = groups.len();
            let group = *groups.entry(value.denominator.clone()).or_insert_with(|| {
                denominators.push(value.denominator.clone());
                next
            });
            pending.push((slot, value, group));
        }
        for (slot, value, group) in pending {
            self.ops
                .push(Op::new(OpTag::Pop, slot, CoefRef(CONSTANT_FLAG)));
            let numerator = &value.numerator;
            for (term, coefficient) in numerator.coefficients.iter().enumerate() {
                let exponents = numerator.exponents(term).to_vec();
                let constant = Coefficient {
                    numerator: numerator.constant(coefficient.clone()),
                    denominator: numerator.one(),
                };
                let reference = self.intern(&constant)?;
                match index.get(&(group, exponents.clone())) {
                    Some(&element) => {
                        self.ops
                            .push(Op::new(OpTag::Add, basis[element].2, reference));
                    }
                    None => {
                        let accumulator = self.next_slot;
                        if accumulator >= SLOT_LIMIT {
                            return Err(error(format!(
                                "too many simultaneously live frontier slots (at most {})",
                                SLOT_LIMIT - 1
                            )));
                        }
                        self.next_slot += 1;
                        self.ops.push(Op::new(OpTag::New, accumulator, reference));
                        index.insert((group, exponents.clone()), basis.len());
                        basis.push((group, exponents, accumulator));
                    }
                }
            }
        }
        let mut target = rewrite.live;
        for (group, exponents, accumulator) in &basis {
            let template = &denominators[*group];
            let monomial = Coefficient {
                numerator: template.monomial(
                    symbolica::domains::integer::Integer::one(),
                    exponents.clone(),
                ),
                denominator: template.one(),
            };
            let denominator = Coefficient {
                numerator: template.clone(),
                denominator: template.one(),
            };
            let function = self
                .context
                .try_div(&monomial, &denominator, self.limits)
                .map_err(ReductionError::from)?;
            let reference = self.intern(&function)?;
            self.ops
                .push(Op::new(OpTag::Pop, *accumulator, CoefRef(CONSTANT_FLAG)));
            match target {
                Some(slot) => self.ops.push(Op::new(OpTag::TermAdd, slot, reference)),
                None => {
                    let slot = self.terminal_slots;
                    if slot >= SLOT_LIMIT {
                        return Err(error(format!(
                            "too many terminal accumulators (at most {})",
                            SLOT_LIMIT - 1
                        )));
                    }
                    self.terminal_slots += 1;
                    self.ops.push(Op::new(OpTag::TermNew, slot, reference));
                    target = Some(slot);
                }
            }
        }
        match (rewrite.keep, target) {
            (true, Some(slot)) => match terminal {
                Some(weight) => {
                    weight.slot = slot;
                    if let Some(probe) = probe {
                        weight.probe = probe;
                    }
                }
                None => {
                    *terminal = Some(ModularWeight {
                        slot,
                        probe: probe.ok_or_else(|| error("a new tail terminal has no probe"))?,
                    })
                }
            },
            (true, None) => {
                return Err(error(
                    "the forward pass kept a tail terminal that no entry reaches",
                ));
            }
            (false, target) => {
                // Erased (or never reached): every replay verifies that the
                // adjoint sum is zero.
                if let Some(slot) = target {
                    self.ops
                        .push(Op::new(OpTag::TermCancel, slot, CoefRef(CONSTANT_FLAG)));
                }
                *terminal = None;
            }
        }
        Ok(super::TailRewriteReport {
            denominators: denominators.len(),
            products: basis.len(),
        })
    }
}

/// Append one JSON line per modular request when requested by the caller's
/// environment (prototype instrumentation, no effect on results).
pub(crate) fn report_statistics(statistics: &ModularStatistics) {
    #[cfg(test)]
    REPORTED.with(|reported| reported.borrow_mut().push(statistics.clone()));
    report_line(&statistics.to_json());
}

/// `text` as the body of a JSON string (statistics lines only).
fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// memlow1 (coordinator 2026-12-03): one stats line on the dense polynomial
/// coefficients a replay batch evaluates: the histograms of numerator and
/// denominator degrees, the significant bits of their integer coefficients
/// (classes up to 63, 127, 255, 511, 1023 bits and above), and the factor
/// basis: its factors and how many denominators were factored to find them
/// (a lift that switched to sampled stops at the threshold).
fn table_profile(
    polynomials: &DenseTable,
    basis_factors: usize,
    factored_denominators: usize,
) -> String {
    let mut numerator_degrees: BTreeMap<usize, u64> = BTreeMap::new();
    let mut denominator_degrees: BTreeMap<usize, u64> = BTreeMap::new();
    let mut numerator_bits = [0u64; 6];
    let mut denominator_bits = [0u64; 6];
    let class = |bits: u64| match bits {
        0..=63 => 0,
        64..=127 => 1,
        128..=255 => 2,
        256..=511 => 3,
        512..=1023 => 4,
        _ => 5,
    };
    for index in 0..polynomials.len() {
        let polynomial = polynomials.dense(index);
        *numerator_degrees
            .entry(polynomial.numerator.len().saturating_sub(1))
            .or_default() += 1;
        *denominator_degrees
            .entry(polynomial.denominator.len().saturating_sub(1))
            .or_default() += 1;
        for coefficient in &polynomial.numerator {
            numerator_bits[class(coefficient.significant_bits())] += 1;
        }
        for coefficient in &polynomial.denominator {
            denominator_bits[class(coefficient.significant_bits())] += 1;
        }
    }
    let histogram = |map: &BTreeMap<usize, u64>| {
        map.iter()
            .map(|(degree, count)| format!("[{degree},{count}]"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let classes = |bits: &[u64; 6]| {
        bits.iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "{{\"stage\":\"table\",\"polynomials\":{},\"table_bytes\":{},\"numerator_degrees\":[{}],\
         \"denominator_degrees\":[{}],\"numerator_bits_classes\":[{}],\
         \"denominator_bits_classes\":[{}],\"bits_class_bounds\":[63,127,255,511,1023],\
         \"basis_factors\":{basis_factors},\"factored_denominators\":{factored_denominators}}}",
        polynomials.len(),
        polynomials.bytes(),
        histogram(&numerator_degrees),
        histogram(&denominator_degrees),
        classes(&numerator_bits),
        classes(&denominator_bits),
    )
}

/// memlow1 item (i): polynomial references reach the dense table in order.
fn in_order(table: &DenseTable, index: usize) -> Result<(), ReductionError> {
    if index == table.len() {
        Ok(())
    } else {
        Err(error(format!(
            "the dense table expects polynomial {} next, not {index}",
            table.len()
        )))
    }
}

pub(super) fn report_line(line: &str) {
    if let Some(path) = std::env::var_os("RUSTRED_ORDERED_MODULAR_STATS") {
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

#[cfg(test)]
thread_local! {
    static REPORTED: std::cell::RefCell<Vec<ModularStatistics>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// par-merge: the bytes of every trace recorded on this thread.
    static RECORDED_TRACES: std::cell::RefCell<Vec<Vec<u8>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// par-merge: the traces recorded on the current thread since the last call,
/// as bytes ([`Trace::canonical_bytes`]; tests only).
#[cfg(test)]
pub(crate) fn take_recorded_traces() -> Vec<Vec<u8>> {
    RECORDED_TRACES.with(|traces| std::mem::take(&mut *traces.borrow_mut()))
}

#[cfg(test)]
impl Trace {
    /// Every byte the replays read (ops with slots and references, the
    /// coefficient tables in interning order, slot counts) and the phase
    /// starts and coefficient lookups of the recording.
    fn canonical_bytes(&self, lookups: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for op in &self.ops {
            out.extend_from_slice(&op.raw().0.to_le_bytes());
            out.extend_from_slice(&op.raw().1.to_le_bytes());
        }
        out.extend_from_slice(b"|constants|");
        for (numerator, denominator) in &self.constants {
            out.extend_from_slice(format!("{numerator}/{denominator};").as_bytes());
        }
        out.extend_from_slice(b"|polynomials|");
        for index in 0..self.polynomials.len() {
            let polynomial = self.polynomials.dense(index);
            out.extend_from_slice(
                format!("{:?};", (&polynomial.numerator, &polynomial.denominator)).as_bytes(),
            );
        }
        out.extend_from_slice(
            format!(
                "|slots {} {}|phases {:?}|lookups {lookups}",
                self.slots, self.terminal_slots, self.phase_starts
            )
            .as_bytes(),
        );
        out
    }
}

/// Statistics reported on the current thread since the last call (tests only).
#[cfg(test)]
pub(crate) fn take_reported_statistics() -> Vec<ModularStatistics> {
    REPORTED.with(|reported| std::mem::take(&mut *reported.borrow_mut()))
}

/// vk5l-physrun channel replay: the per-channel inputs of the next modular
/// request on this thread (type-erased `Vec<BTreeMap<Key, Coefficient>>`),
/// and the per-channel terminal maps it leaves behind.
pub(crate) mod channels {
    use std::any::Any;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    use crate::algebra::Coefficient;
    use crate::family::IntegralKey;
    use crate::reduction::ReductionError;

    /// pbatch1 R1: why a channel request declined: the joint route cannot
    /// give this call's results, a reduction of each channel alone can (or
    /// meets that channel's own error). Recorded where the joint route refuses
    /// ([`declined`]) and read by the typed entry
    /// (`PLibrary::try_reduce_channels`); the error itself is unchanged, so
    /// the existing entries see the same error as before.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Decline {
        /// Per-channel conditions with the adjoint tail on.
        AdjointTail,
        /// A channel's nonzero input is not an input of the mixed recording.
        InputVanishedInMix,
        /// A mixed input vanishes at both probe points of the recording.
        MixVanishesAtProbes,
        /// An erasure of the mixed recording does not hold for a channel: in
        /// the per-input guard pass, or (`replay`) at a point of the
        /// channel's replay (its `Cancel` check).
        MixErasureFails { replay: bool },
    }

    /// pbatch1 R1: one channel's output of a channel replay. The echo travels
    /// with the channel's terms from the replay loop to the caller, so that a
    /// result filed under another channel is caught.
    pub(crate) struct ChannelOut {
        pub echo: [u8; 32],
        pub terms: BTreeMap<IntegralKey, Coefficient>,
        /// Wall seconds of the channel's slice, compaction and replay.
        pub replay_seconds: f64,
        /// Its replayed points, trace operations and lifted primes.
        pub points: usize,
        pub ops: usize,
        pub primes: usize,
    }

    thread_local! {
        static IN: RefCell<Option<Box<dyn Any>>> = const { RefCell::new(None) };
        static OUT: RefCell<Option<Vec<ChannelOut>>> = const { RefCell::new(None) };
        /// opcount1 grouped rows: the next channel request derives each
        /// channel's own nonzero conditions ([`set_per_input_conditions`]).
        static PER_INPUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static OUT_CONDITIONS: RefCell<Option<Vec<Vec<Coefficient>>>> = const { RefCell::new(None) };
        /// pbatch1 R1: the caller's echo per channel, the decline of the
        /// last channel request (with its channel when known), and its walk
        /// and guard-pass seconds.
        static ECHOES: RefCell<Option<Vec<[u8; 32]>>> = const { RefCell::new(None) };
        static DECLINED: Cell<Option<(Decline, Option<usize>)>> = const { Cell::new(None) };
        static SECONDS: Cell<(f64, f64)> = const { Cell::new((0.0, 0.0)) };
    }

    /// The channels of the next modular request on this thread, their mix
    /// weights and one echo per channel (pbatch1 R1: returned with the
    /// channel's terms; any value, e.g. zeros, when the caller checks none).
    pub(crate) fn set<K: 'static>(
        channels: Vec<BTreeMap<K, Coefficient>>,
        lambdas: Vec<u64>,
        echoes: Vec<[u8; 32]>,
    ) {
        IN.with(|cell| *cell.borrow_mut() = Some(Box::new((channels, lambdas))));
        OUT.with(|cell| *cell.borrow_mut() = None);
        OUT_CONDITIONS.with(|cell| *cell.borrow_mut() = None);
        ECHOES.with(|cell| *cell.borrow_mut() = Some(echoes));
        DECLINED.with(|cell| cell.set(None));
        SECONDS.with(|cell| cell.set((0.0, 0.0)));
    }

    /// pbatch1 R1: the echoes [`set`] stored (taken by the channel replay).
    pub(crate) fn take_echoes() -> Option<Vec<[u8; 32]>> {
        ECHOES.with(|cell| cell.borrow_mut().take())
    }

    /// pbatch1 R1: record that the joint route declined (the first decline
    /// of a request wins) and return `error` unchanged.
    pub(crate) fn declined(
        decline: Decline,
        channel: Option<usize>,
        error: ReductionError,
    ) -> ReductionError {
        DECLINED.with(|cell| {
            if cell.get().is_none() {
                cell.set(Some((decline, channel)));
            }
        });
        error
    }

    /// pbatch1 R1: the decline of the last channel request on this thread.
    pub(crate) fn take_declined() -> Option<(Decline, Option<usize>)> {
        DECLINED.with(|cell| cell.take())
    }

    /// pbatch1 R1: the wall seconds of the joint walk and of the per-input
    /// guard pass of the last channel request on this thread.
    pub(crate) fn set_seconds(walk: f64, guards: f64) {
        SECONDS.with(|cell| cell.set((walk, guards)));
    }

    pub(crate) fn take_seconds() -> (f64, f64) {
        SECONDS.with(|cell| cell.replace((0.0, 0.0)))
    }

    /// opcount1 grouped rows: whether the next channel request on this thread
    /// derives per-channel nonzero conditions (set before [`set`]; cleared by
    /// [`take_out`]).
    pub(crate) fn set_per_input_conditions(on: bool) {
        PER_INPUT.with(|cell| cell.set(on));
    }

    pub(crate) fn per_input_conditions() -> bool {
        PER_INPUT.with(std::cell::Cell::get)
    }

    /// opcount1 grouped rows: the per-channel nonzero conditions the last
    /// channel request left (`None`: not derived).
    pub(crate) fn take_out_conditions() -> Option<Vec<Vec<Coefficient>>> {
        OUT_CONDITIONS.with(|cell| cell.borrow_mut().take())
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn take<K: 'static>() -> Option<(Vec<BTreeMap<K, Coefficient>>, Vec<u64>)> {
        IN.with(|cell| cell.borrow_mut().take())
            .and_then(|boxed| {
                boxed
                    .downcast::<(Vec<BTreeMap<K, Coefficient>>, Vec<u64>)>()
                    .ok()
            })
            .map(|boxed| *boxed)
    }

    pub(crate) fn put_out(out: Vec<ChannelOut>, conditions: Option<Vec<Vec<Coefficient>>>) {
        OUT.with(|cell| *cell.borrow_mut() = Some(out));
        OUT_CONDITIONS.with(|cell| *cell.borrow_mut() = conditions);
    }

    /// The per-channel outputs of the last channel request on this thread;
    /// clears its inputs, echoes and per-input switch.
    pub(crate) fn take_out() -> Option<Vec<ChannelOut>> {
        IN.with(|cell| cell.borrow_mut().take());
        ECHOES.with(|cell| cell.borrow_mut().take());
        PER_INPUT.with(|cell| cell.set(false));
        OUT.with(|cell| cell.borrow_mut().take())
    }
}

/// pbatch1 R1: the zero-decision refusals of the sampled and polynomial
/// replays (shared with the channel replay, which declines on them).
pub(super) const ZERO_DECISION_REPLAY: &str =
    "a key erased as exactly zero in the recording pass is nonzero in a replay";
pub(super) const ZERO_DECISION_POLYNOMIAL: &str =
    "a key erased as exactly zero in the recording pass is nonzero in a polynomial replay";

/// walk1 (batch-5 EN-4): the coefficient renumbering of
/// [`ModularRecorder::compact_for_channel`] as state carried from op to op, so
/// that a channel's slice can stream through it: coefficients renumbered
/// densely in first-use order (constants and polynomials apart; equal
/// channel inputs share one entry, as the interning of an ordinary request
/// would), inputs replaced by the channel's (`patched`, by entry index).
struct ChannelCompactor<'a> {
    patched: &'a std::collections::HashMap<u32, Coefficient>,
    entry_of: &'a std::collections::HashMap<u32, u32>,
    renumber: std::collections::HashMap<u32, u32>,
    by_value: std::collections::HashMap<Coefficient, u32>,
    entries: Vec<Coefficient>,
    entry_refs: Vec<CoefRef>,
    constants: u32,
    polynomials: u32,
}

impl<'a> ChannelCompactor<'a> {
    fn new(
        patched: &'a std::collections::HashMap<u32, Coefficient>,
        entry_of: &'a std::collections::HashMap<u32, u32>,
    ) -> Self {
        Self {
            patched,
            entry_of,
            renumber: std::collections::HashMap::new(),
            by_value: std::collections::HashMap::new(),
            entries: Vec::new(),
            entry_refs: Vec::new(),
            constants: 0,
            polynomials: 0,
        }
    }

    /// Renumber the coefficient of the next op of the channel (in order).
    fn renumber(&mut self, recorder: &ModularRecorder, op: &mut Op) -> Result<(), ReductionError> {
        if matches!(op.tag(), OpTag::Pop | OpTag::Cancel | OpTag::TermCancel) {
            return Ok(());
        }
        let old = op.coefficient().0;
        if let Some(&new) = self.renumber.get(&old) {
            op.set_coefficient(CoefRef(new));
            return Ok(());
        }
        let entry = *self
            .entry_of
            .get(&old)
            .ok_or_else(|| error("a trace op names no interned coefficient"))?;
        if let Some(value) = self.patched.get(&entry)
            && let Some(&shared) = self.by_value.get(value)
        {
            self.renumber.insert(old, shared);
            op.set_coefficient(CoefRef(shared));
            return Ok(());
        }
        let reference = if op.coefficient().is_constant() {
            self.constants += 1;
            (self.constants - 1) | CONSTANT_FLAG
        } else {
            self.polynomials += 1;
            self.polynomials - 1
        };
        self.entries.push(match self.patched.get(&entry) {
            Some(value) => {
                self.by_value.insert(value.clone(), reference);
                value.clone()
            }
            None => recorder.entries.get(entry as usize)?.into_owned(),
        });
        self.entry_refs.push(CoefRef(reference));
        self.renumber.insert(old, reference);
        op.set_coefficient(CoefRef(reference));
        Ok(())
    }

    /// The channel's recorder: everything `finish` reads, the renumbered
    /// entries, no ops (the caller sets them or the spill).
    fn into_channel(self, recorder: &ModularRecorder) -> ModularRecorder {
        let mut copy = recorder.clone_for_channel();
        copy.entries = entries::Entries::from_vec(self.entries);
        copy.entry_refs = self.entry_refs;
        copy.constant_count = self.constants;
        copy.polynomial_count = self.polynomials;
        copy
    }
}

/// [`slice_channel`] collecting the ops in memory.
fn slice_channel(
    ops: &[Op],
    live: &[bool],
    slots: usize,
    terminal_slots: usize,
    expands: Option<&[u64]>,
) -> Result<SlicedChannel, ReductionError> {
    let mut out = Vec::with_capacity(ops.len() / 2);
    let shape = slice_channel_into(ops, live, slots, terminal_slots, expands, |op| {
        out.push(op);
        Ok(())
    })?;
    Ok(SlicedChannel { ops: out, shape })
}

/// vk5l-physrun channel replay: the ops of a trace recorded over mixed inputs
/// that one channel needs: `live[k]` tells whether the k-th admitted input
/// (the k-th `Init`) is nonzero for the channel. An op whose source is zero
/// for the channel adds nothing and is dropped; an addition into a slot that
/// is zero for the channel becomes an assignment; erasure checks of slots
/// that are zero for the channel are dropped. The replayed values are those
/// of the full trace with the channel's inputs, exactly. A terminal slot that
/// would have to be reset to zero after a live write is refused (the caller
/// falls back). walk1 (batch-5 EN-4): each op of the slice goes to `emit`,
/// in order, as it is made.
fn slice_channel_into(
    ops: &[Op],
    live: &[bool],
    slots: usize,
    terminal_slots: usize,
    // opcount1 grouped rows: bit p = the channel's weight at the p-th `Pop`
    // is nonzero at the probe points (`ModularRecorder::channel_guards`); a
    // popped key the channel does not expand is then sliced like one that is
    // structurally zero for it (its step adds nothing for the channel).
    // `None`: structural slicing only.
    expands: Option<&[u64]>,
    mut emit: impl FnMut(Op) -> Result<(), ReductionError>,
) -> Result<SlicedShape, ReductionError> {
    let mut pops = 0usize;
    // Liveness per union slot, and the channel's own dense slot numbering.
    let mut slot_live = vec![false; slots];
    let mut slot_map: Vec<u32> = vec![u32::MAX; slots];
    let mut free: Vec<u32> = Vec::new();
    let mut next_slot = 0u32;
    let mut term_live = vec![false; terminal_slots];
    let mut term_written = vec![false; terminal_slots];
    let mut term_map: Vec<u32> = vec![u32::MAX; terminal_slots];
    let mut next_term = 0u32;
    let mut active = false;
    let mut popped: Option<usize> = None;
    let mut inputs = live.iter();
    let map =
        |slot: usize, slot_map: &mut Vec<u32>, free: &mut Vec<u32>, next_slot: &mut u32| -> u32 {
            if slot_map[slot] == u32::MAX {
                slot_map[slot] = free.pop().unwrap_or_else(|| {
                    *next_slot += 1;
                    *next_slot - 1
                });
            }
            slot_map[slot]
        };
    let release = |slot: usize, slot_map: &mut Vec<u32>, free: &mut Vec<u32>| {
        if slot_map[slot] != u32::MAX {
            free.push(slot_map[slot]);
            slot_map[slot] = u32::MAX;
        }
    };
    let term = |slot: usize, term_map: &mut Vec<u32>, next_term: &mut u32| -> u32 {
        if term_map[slot] == u32::MAX {
            term_map[slot] = *next_term;
            *next_term += 1;
        }
        term_map[slot]
    };
    for op in ops {
        let slot = op.slot();
        match op.tag() {
            OpTag::Init => {
                let on = *inputs
                    .next()
                    .ok_or_else(|| error("more inputs in the trace than in the channel"))?;
                slot_live[slot] = on;
                if on {
                    let s = map(slot, &mut slot_map, &mut free, &mut next_slot);
                    emit(Op::new(OpTag::Init, s, op.coefficient()))?;
                }
            }
            OpTag::Pop => {
                // The slot popped before is freed at the end of its step.
                if let Some(previous) = popped.take() {
                    release(previous, &mut slot_map, &mut free);
                    slot_live[previous] = false;
                }
                popped = Some(slot);
                active = slot_live[slot]
                    && expands.is_none_or(|bits| bits[pops / 64] >> (pops % 64) & 1 == 1);
                pops += 1;
                if active {
                    emit(Op::bare(OpTag::Pop, slot_map[slot]))?;
                } else if slot_live[slot] {
                    // opcount1 (review SF-1): a live slot whose step the
                    // channel does not expand (its weight is zero at the probe
                    // points: `channel_guards`) is an erasure for the channel,
                    // as a request of its inputs alone records it: a `Cancel`
                    // that every replay point checks, then the slot is free.
                    emit(Op::bare(OpTag::Cancel, slot_map[slot]))?;
                    release(slot, &mut slot_map, &mut free);
                    slot_live[slot] = false;
                }
            }
            OpTag::New => {
                if active {
                    let s = map(slot, &mut slot_map, &mut free, &mut next_slot);
                    emit(Op::new(OpTag::New, s, op.coefficient()))?;
                    slot_live[slot] = true;
                } else {
                    release(slot, &mut slot_map, &mut free);
                    slot_live[slot] = false;
                }
            }
            OpTag::Add => {
                if active {
                    let tag = if slot_live[slot] {
                        OpTag::Add
                    } else {
                        OpTag::New
                    };
                    let s = map(slot, &mut slot_map, &mut free, &mut next_slot);
                    emit(Op::new(tag, s, op.coefficient()))?;
                    slot_live[slot] = true;
                }
            }
            OpTag::Cancel => {
                if slot_live[slot] {
                    emit(Op::bare(OpTag::Cancel, slot_map[slot]))?;
                }
                release(slot, &mut slot_map, &mut free);
                slot_live[slot] = false;
            }
            OpTag::TermNew => {
                if active {
                    let t = term(slot, &mut term_map, &mut next_term);
                    emit(Op::new(OpTag::TermNew, t, op.coefficient()))?;
                    term_live[slot] = true;
                    term_written[slot] = true;
                } else {
                    if term_written[slot] {
                        return Err(error("a terminal slot would need a reset to zero"));
                    }
                    term_live[slot] = false;
                }
            }
            OpTag::TermAdd => {
                if active {
                    let tag = if term_live[slot] {
                        OpTag::TermAdd
                    } else {
                        OpTag::TermNew
                    };
                    let t = term(slot, &mut term_map, &mut next_term);
                    emit(Op::new(tag, t, op.coefficient()))?;
                    term_live[slot] = true;
                    term_written[slot] = true;
                }
            }
            OpTag::TermCancel => {
                if term_live[slot] {
                    emit(Op::bare(OpTag::TermCancel, term_map[slot]))?;
                }
            }
        }
    }
    if inputs.next().is_some() {
        return Err(error("fewer inputs in the trace than in the channel"));
    }
    Ok(SlicedShape {
        slots: next_slot,
        terminal_slots: next_term,
        term_map,
    })
}

/// One channel's slice of a mixed trace ([`slice_channel`]).
struct SlicedChannel {
    ops: Vec<Op>,
    shape: SlicedShape,
}

/// The slots of a channel's slice ([`slice_channel_into`]).
struct SlicedShape {
    slots: u32,
    terminal_slots: u32,
    /// union terminal slot -> channel terminal slot (`u32::MAX`: never written).
    term_map: Vec<u32>,
}

#[cfg(test)]
mod channel_slice_tests {
    use super::*;

    /// Two inputs; the channel keeps only the second: the first input's ops
    /// go, an addition into a slot that is zero for the channel becomes an
    /// assignment, slots and terminals are renumbered densely.
    #[test]
    fn a_channel_slice_keeps_only_what_its_inputs_reach() {
        let c = CoefRef(0);
        let ops = vec![
            Op::new(OpTag::Init, 0, c),
            Op::new(OpTag::Init, 1, c),
            Op::bare(OpTag::Pop, 0),
            Op::new(OpTag::New, 2, c),
            Op::new(OpTag::TermNew, 0, c),
            Op::bare(OpTag::Pop, 1),
            Op::new(OpTag::Add, 2, c),
            Op::new(OpTag::TermNew, 1, c),
            Op::bare(OpTag::Pop, 2),
            Op::new(OpTag::TermAdd, 1, c),
        ];
        let sliced = slice_channel(&ops, &[false, true], 3, 2, None).unwrap();
        let tags: Vec<OpTag> = sliced.ops.iter().map(|op| op.tag()).collect();
        assert_eq!(
            tags,
            vec![
                OpTag::Init,
                OpTag::Pop,
                OpTag::New,
                OpTag::TermNew,
                OpTag::Pop,
                OpTag::TermAdd
            ]
        );
        assert_eq!(sliced.shape.terminal_slots, 1);
        assert_eq!(sliced.shape.term_map[1], 0);
        assert_eq!(sliced.shape.term_map[0], u32::MAX);
        assert!(sliced.shape.slots <= 2);
    }

    /// opcount1 (review SF-1): numeric slicing. Both inputs are live for the
    /// channel, but it does not expand the first popped key (its weight is
    /// zero at the probe points: bit 0 of `expands` is 0): the slice records
    /// that erasure as a `Cancel` of the key's slot, which every replay point
    /// checks (as a request of the channel's inputs alone records it), drops
    /// the key's step, and keeps the second key's.
    /// walk1 (batch-5 EN-4): the streamed slice (ops handed out one by one,
    /// cut into blocks as the spill writes them) is the collected slice, op
    /// for op, with the same slots.
    #[test]
    fn a_streamed_channel_slice_is_the_collected_one() {
        let c = CoefRef(0);
        let ops = vec![
            Op::new(OpTag::Init, 0, c),
            Op::new(OpTag::Init, 1, c),
            Op::bare(OpTag::Pop, 0),
            Op::new(OpTag::New, 2, c),
            Op::new(OpTag::TermNew, 0, c),
            Op::bare(OpTag::Pop, 1),
            Op::new(OpTag::Add, 2, c),
            Op::new(OpTag::TermNew, 1, c),
            Op::bare(OpTag::Pop, 2),
            Op::new(OpTag::TermAdd, 1, c),
        ];
        for live in [[true, true], [false, true], [true, false]] {
            let collected = slice_channel(&ops, &live, 3, 2, None).unwrap();
            let (mut blocks, mut block) = (Vec::new(), Vec::new());
            let shape = slice_channel_into(&ops, &live, 3, 2, None, |op| {
                block.push(op);
                if block.len() == 2 {
                    blocks.push(std::mem::take(&mut block));
                }
                Ok(())
            })
            .unwrap();
            blocks.push(block);
            let raw = |ops: &[Op]| ops.iter().map(|op| op.raw()).collect::<Vec<_>>();
            assert_eq!(raw(&blocks.concat()), raw(&collected.ops), "{live:?}");
            assert_eq!(
                (shape.slots, shape.terminal_slots, &shape.term_map),
                (
                    collected.shape.slots,
                    collected.shape.terminal_slots,
                    &collected.shape.term_map
                ),
                "{live:?}"
            );
        }
    }

    #[test]
    fn an_unexpanded_live_key_is_an_erasure_check_of_the_channel() {
        let c = CoefRef(0);
        let ops = vec![
            Op::new(OpTag::Init, 0, c),
            Op::new(OpTag::Init, 1, c),
            Op::bare(OpTag::Pop, 0),
            Op::new(OpTag::New, 2, c),
            Op::new(OpTag::TermNew, 0, c),
            Op::bare(OpTag::Pop, 1),
            Op::new(OpTag::TermAdd, 1, c),
        ];
        // pop 0: not expanded; pop 1: expanded.
        let expands = [0b10u64];
        let sliced = slice_channel(&ops, &[true, true], 3, 2, Some(&expands)).unwrap();
        let tags: Vec<OpTag> = sliced.ops.iter().map(|op| op.tag()).collect();
        assert_eq!(
            tags,
            vec![
                OpTag::Init,
                OpTag::Init,
                OpTag::Cancel,
                OpTag::Pop,
                OpTag::TermNew
            ]
        );
        // The Cancel names the first key's (channel) slot, the Pop the second's.
        assert_eq!(sliced.ops[2].slot(), sliced.ops[0].slot());
        assert_eq!(sliced.ops[3].slot(), sliced.ops[1].slot());
        assert_ne!(sliced.ops[2].slot(), sliced.ops[3].slot());
        // The first key's step (a child and a terminal) is gone.
        assert_eq!(sliced.shape.terminal_slots, 1);
        assert_eq!(sliced.shape.term_map[0], u32::MAX);
        assert_eq!(sliced.shape.term_map[1], 0);
        // Structural slicing alone (no probe verdicts) keeps both steps.
        let structural = slice_channel(&ops, &[true, true], 3, 2, None).unwrap();
        assert!(structural.ops.iter().all(|op| op.tag() != OpTag::Cancel));
    }

    /// opcount1 (review SF-2): a channel recording with per-channel conditions
    /// refuses a tail rewrite, because its step guard log indexes the recorded
    /// Pops that the rewrite replaces (the caller then reduces the channels one
    /// by one).
    #[test]
    fn a_tail_rewrite_is_refused_while_a_step_guard_log_exists() {
        use super::super::{OrderedWeights, TailRewrite};
        let context = CoefficientContext::try_new(["d"]).unwrap();
        let (common, lifter) = Lifter::of(OrderedWeightArithmetic::ModularSampled(
            Default::default(),
            Default::default(),
        ))
        .unwrap();
        let mut recorder =
            ModularRecorder::try_new(&context, ReductionLimits::default(), common, lifter).unwrap();
        recorder.set_multi();
        recorder.set_step_guard_log();
        let refused = recorder.rewrite_tail(
            TailRewrite {
                ops: 0,
                entries: &[],
                live: None,
                keep: false,
            },
            &mut None,
            None,
        );
        let error = refused.expect_err("a guard log refuses the tail rewrite");
        assert!(format!("{error:?}").contains("guard log"), "{error:?}");
    }
}

/// walk1 W1 (a): the split slot field.
#[cfg(test)]
mod slot_field_tests {
    use super::*;

    const REFERENCES: [u32; 8] = [
        0,
        7,
        COEFFICIENT_INDEX_LIMIT - 1,
        CONSTANT_FLAG,
        CONSTANT_FLAG | 5,
        CONSTANT_FLAG | (COEFFICIENT_INDEX_LIMIT - 1),
        1 << 20,
        (1 << 27) | 1,
    ];

    /// At the production split (29) and at a lowered one (12): every tag,
    /// slot and reference round-trips; below 2^low the words are exactly the
    /// old encoding `((tag << low) | slot, reference)`.
    #[test]
    fn the_op_codec_round_trips_and_is_the_old_encoding_below_the_split() {
        for low in [29_u32, 12] {
            let limit = op_codec::slot_limit(low);
            let split = 1_u32 << low;
            let slots = [
                0,
                1,
                split - 1,
                split,
                split + 5,
                2 * split + 3,
                limit / 2 + 9,
                limit - 1,
            ];
            for tag in 0..8_u32 {
                for &slot in &slots {
                    for &reference in &REFERENCES {
                        let (word, coefficient) = op_codec::encode(low, tag, slot, reference);
                        assert_eq!(
                            op_codec::slot(low, word, coefficient),
                            slot,
                            "low {low} slot {slot}"
                        );
                        assert_eq!(op_codec::coefficient(coefficient), reference);
                        assert_eq!(word >> low, tag);
                        if slot < split {
                            assert_eq!((word, coefficient), ((tag << low) | slot, reference));
                        }
                    }
                }
            }
        }
        assert_eq!(op_codec::slot_limit(29), u32::MAX);
        assert_eq!(op_codec::slot_limit(12), 1 << 15);
        assert_eq!(SLOT_LIMIT, op_codec::slot_limit(SLOT_BITS));
    }

    /// A reference at 2^28 would wrap into the slot: refused, never encoded.
    #[test]
    #[should_panic(expected = "reaches into the slot bits")]
    fn a_reference_at_2_28_is_refused_by_the_codec() {
        let _ = op_codec::encode(29, OpTag::Add as u32, 3, COEFFICIENT_INDEX_LIMIT);
    }

    /// A slot at the limit is refused, never wrapped.
    #[test]
    #[should_panic(expected = "beyond the op encoding")]
    fn a_slot_at_the_limit_is_refused_by_the_codec() {
        let _ = op_codec::encode(12, OpTag::New as u32, op_codec::slot_limit(12), 0);
    }

    /// Ops above the split (this test build's split is 12 bits): slot, tag
    /// and reference read back, and a reference rewrite keeps the slot.
    #[test]
    fn an_op_above_the_split_keeps_its_slot_through_a_reference_rewrite() {
        let slot = (1_u32 << SLOT_BITS) * 5 + 3;
        let mut op = Op::new(OpTag::Add, slot, CoefRef(5));
        assert_eq!(
            (op.tag(), op.slot(), op.coefficient()),
            (OpTag::Add, slot as usize, CoefRef(5))
        );
        op.set_coefficient(CoefRef(CONSTANT_FLAG | 9));
        assert_eq!(
            (op.tag(), op.slot(), op.coefficient()),
            (OpTag::Add, slot as usize, CoefRef(CONSTANT_FLAG | 9))
        );
        let bare = Op::bare(OpTag::Pop, slot);
        assert_eq!(
            (bare.tag(), bare.slot(), bare.coefficient()),
            (OpTag::Pop, slot as usize, CoefRef(CONSTANT_FLAG))
        );
    }

    /// Resume states: counts and references beyond this binary's limits are
    /// refused with a message, never truncated.
    #[test]
    fn resume_numbers_beyond_the_limits_are_refused() {
        assert_eq!(resume_u32(5, 10, "x"), Ok(5));
        assert!(resume_u32(11, 10, "x").is_err());
        assert!(resume_u32(1 << 40, u32::MAX, "x").is_err());
        assert_eq!(
            resume_reference(u64::from(CONSTANT_FLAG | 7)),
            Ok(CONSTANT_FLAG | 7)
        );
        assert_eq!(
            resume_reference(u64::from(COEFFICIENT_INDEX_LIMIT - 1)),
            Ok(COEFFICIENT_INDEX_LIMIT - 1)
        );
        assert!(resume_reference(u64::from(COEFFICIENT_INDEX_LIMIT)).is_err());
        assert!(resume_reference(u64::from(CONSTANT_FLAG | COEFFICIENT_INDEX_LIMIT)).is_err());
        assert!(resume_reference(1 << 33).is_err());
    }

    /// The layered mode keeps the low field.
    #[test]
    #[should_panic(expected = "beyond the 29-bit field")]
    fn a_layered_op_beyond_the_low_field_is_refused() {
        let _ = Op::layered(OpTag::New, LAYERED_SLOT_LIMIT + 1, 3);
    }
}
