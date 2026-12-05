//! memlow2 (B): the recorded program in a step order that needs fewer live
//! slots, for the sampled replay.
//!
//! The scheduler records the steps in its own pop order (phase by phase);
//! the replay may run them in any order in which every key is popped after
//! all its contributions. On p55 8.43 M slots are live at the end of Route 7
//! (keys of Apply 7 wait for their phase). No single order is best on every
//! program (ready-queue order: p55 4.79 M, but p46 7.36 -> 7.98 M), so the
//! transform simulates the peak of live slots of a few orders (one pass
//! each) and replays the best, or keeps the recorded order when it wins:
//! - `fewest births`: among the ready steps, the one that creates the fewest
//!   new keys first (ties: first ready first); p55 5.86 M, p46 6.45 M;
//! - `b012`: steps creating 0, 1, then 2 or more new keys, first ready first
//!   inside each class; p55 4.49 M, p46 7.57 M.
//!
//! The transform, before the first sampled replay of a trace:
//! 1. validate the program and number its key instances (an `Init` or a
//!    `New` starts one; a `Pop` or a `Cancel` ends it): per instance its
//!    writes and its end, per step (`Pop`) its op position and its births;
//! 2. resolve the ops: the slot field of every weight op becomes its
//!    instance (in place for a trace in memory, restored when the recorded
//!    order is kept; into a temporary spill file beside a mapped trace);
//! 3. order the steps (Kahn's algorithm with the policy's priority) and
//!    count the live slots; keep the best;
//! 4. emit the steps in that order with fresh slots (the lowest free one:
//!    taken at an instance's first write, given back at its `Pop` or
//!    `Cancel`), the
//!    first write of every instance and of every terminal as `New` /
//!    `TermNew` and the others as `Add` / `TermAdd`, a `Cancel` right after
//!    the cancelled instance's last write and the `TermCancel`s at the end;
//!    polynomials renumbered in first-use order of the new program (the
//!    coefficient window stays the identity).
//!
//! Every slot receives the same products, summed in another order (exact in
//! Z_p, canonical residues): every replay value is the same field element.
//! OPT-IN (`RUSTRED_REPLAY_REORDER=on`): the reordered program loses the
//! recorded order's locality. Measured on two five-loop programs at one
//! thread, against the windowed replay in the recorded order: p55 -45 % per
//! point in flight for +39 % replay time (+161 s transform on a mapped
//! trace), p46 -8.5 % for +27 % (+127 s). It pays where memory, not time,
//! bounds the points in flight.
//! DISK (SF-6 of the candidate-1 review): on a mapped (spilled) trace the
//! transform writes the resolved ops and then the reordered program beside
//! it: keep about TWICE the trace's size free on the spill disk (three copies
//! of the program exist at the peak).
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::time::Instant;

use super::dense_table::DenseTable;
use super::spill::{self, OpStore, Spill};
use super::{CONSTANT_FLAG, CoefRef, Op, OpTag, SLOT_LIMIT, Trace, error};
use crate::reduction::ReductionError;

const NONE: u32 = u32::MAX;
/// `end` of an instance: still live after the last op.
const OPEN: u32 = u32::MAX;
/// `end` of an instance: erased by a `Cancel`.
const CANCELLED: u32 = u32::MAX - 1;
/// A candidate order replaces the recorded one only below this share of its
/// peak (a reordered program costs a transform and a temporary file).
const ADOPT_BELOW: f64 = 0.98;

fn enabled() -> bool {
    matches!(
        std::env::var("RUSTRED_REPLAY_REORDER").as_deref(),
        Ok("on" | "1")
    )
}

/// The step orders tried (see the module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Policy {
    FewestBirths,
    B012,
}

impl Policy {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::FewestBirths => "fewest births",
            Self::B012 => "b012",
        }
    }

    /// Priority of a step that became ready as the `tick`-th (smaller first).
    #[inline]
    fn key(self, births: u32, tick: u64) -> u64 {
        let class = match self {
            Self::FewestBirths => births as u64,
            Self::B012 => births.min(2) as u64,
        };
        (class << 40) | (tick & ((1 << 40) - 1))
    }
}

/// What the transform found and did (one stderr line with the replay's
/// progress lines).
pub(super) struct Reordered {
    /// The order replayed (`None`: the recorded one was kept).
    pub chosen: Option<Policy>,
    /// Peak live slots: recorded (as the replay frees slots), and per policy.
    pub recorded: usize,
    pub candidates: Vec<(Policy, usize)>,
    pub slots_before: usize,
    pub slots_after: usize,
    pub instances: usize,
    pub steps: usize,
    pub seconds: f64,
}

/// The structure found by the validating pass.
struct Program {
    /// Per instance: its writes (`New` and `Add`).
    writes: Vec<u32>,
    /// Per instance: the step (`Pop` number) that ends it, or `OPEN` /
    /// `CANCELLED`.
    ends: Vec<u32>,
    /// Per instance: its recorded slot (to restore resolved ops in place).
    slots: Vec<u32>,
    /// Per step: the op index of its `Pop`.
    pops: Vec<u64>,
    /// Per step: the instances it starts (`New` ops).
    births: Vec<u32>,
    /// Ops before the first `Pop` (`Init`, and `Cancel` / `TermCancel`).
    prologue: usize,
    /// Peak live slots of the recorded order when a slot is given back at
    /// its `Pop` (as the reordered programs do).
    peak: usize,
}

/// Validate `ops` as a program of key instances (the recorder's discipline:
/// a slot is written only while free, read only while live; one
/// accumulation per terminal); `None` when it is not one (the recorded
/// order is then kept).
fn validate(ops: &[Op], slots: usize, terminals: usize) -> Option<Program> {
    let mut current = vec![NONE; slots];
    // Per terminal: 0 unwritten, 1 written, 2 cancelled (no write after).
    let mut terminal = vec![0u8; terminals];
    let mut writes: Vec<u32> = Vec::new();
    let mut ends: Vec<u32> = Vec::new();
    let mut instance_slots: Vec<u32> = Vec::new();
    let mut pops: Vec<u64> = Vec::new();
    let mut births: Vec<u32> = Vec::new();
    let mut prologue = None;
    let (mut live, mut peak) = (0usize, 0usize);
    for (index, op) in ops.iter().enumerate() {
        let slot = op.slot();
        let live_instance = |current: &[u32], ends: &[u32]| {
            current
                .get(slot)
                .copied()
                .filter(|&instance| instance != NONE && ends[instance as usize] == OPEN)
        };
        match op.tag() {
            OpTag::Init | OpTag::New => {
                if (op.tag() == OpTag::Init) == prologue.is_some() {
                    return None;
                }
                if slot >= slots || live_instance(&current, &ends).is_some() {
                    return None;
                }
                if writes.len() >= SLOT_LIMIT as usize {
                    return None;
                }
                current[slot] = writes.len() as u32;
                writes.push(u32::from(op.tag() == OpTag::New));
                ends.push(OPEN);
                instance_slots.push(slot as u32);
                if let Some(births) = births.last_mut()
                    && op.tag() == OpTag::New
                {
                    *births += 1;
                }
                live += 1;
                peak = peak.max(live);
            }
            OpTag::Add => {
                prologue?;
                let instance = live_instance(&current, &ends)?;
                writes[instance as usize] += 1;
            }
            OpTag::Pop => {
                let instance = live_instance(&current, &ends)?;
                prologue.get_or_insert(index);
                if pops.len() as u64 >= CANCELLED as u64 {
                    return None;
                }
                ends[instance as usize] = pops.len() as u32;
                pops.push(index as u64);
                births.push(0);
                current[slot] = NONE;
                live -= 1;
            }
            OpTag::Cancel => {
                let instance = live_instance(&current, &ends)?;
                ends[instance as usize] = CANCELLED;
                current[slot] = NONE;
                live -= 1;
            }
            OpTag::TermNew | OpTag::TermAdd => {
                prologue?;
                let state = terminal.get_mut(slot)?;
                if *state == 2 || (op.tag() == OpTag::TermNew && *state == 1) {
                    return None;
                }
                *state = 1;
            }
            OpTag::TermCancel => {
                *terminal.get_mut(slot)? = 2;
            }
        }
    }
    Some(Program {
        writes,
        ends,
        slots: instance_slots,
        pops,
        births,
        prologue: prologue.unwrap_or(ops.len()),
        peak,
    })
}

/// An op with the slot field of a weight op replaced by its instance.
fn resolve_op(op: Op, current: &mut [u32], next: &mut u32) -> Op {
    let slot = op.slot();
    match op.tag() {
        OpTag::Init | OpTag::New => {
            current[slot] = *next;
            *next += 1;
            Op::new(op.tag(), current[slot], op.coefficient())
        }
        OpTag::Add | OpTag::Pop | OpTag::Cancel => {
            Op::new(op.tag(), current[slot], op.coefficient())
        }
        _ => op,
    }
}

/// The directory of a mapped (spilled) store.
fn mapped_dir(ops: &OpStore) -> Option<std::path::PathBuf> {
    match ops {
        OpStore::Mapped { path, .. } => Some(
            path.parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(std::env::temp_dir),
        ),
        OpStore::Memory(_) => None,
    }
}

/// Resolve `trace.ops` (validated): in place in memory (the trace's store is
/// left empty until [`restore`] or the emitted program replaces it), else
/// into a temporary spill file beside the mapped one.
fn resolve(trace: &mut Trace) -> Result<OpStore, ReductionError> {
    let mut current = vec![NONE; trace.slots];
    let mut next = 0u32;
    if let OpStore::Memory(ops) = &mut trace.ops {
        for op in ops.iter_mut() {
            *op = resolve_op(*op, &mut current, &mut next);
        }
        return Ok(OpStore::Memory(std::mem::take(ops)));
    }
    let dir = mapped_dir(&trace.ops).expect("a mapped store");
    let mut spill = Spill::create(dir)?;
    let mut buffer = Vec::with_capacity(spill::block_ops());
    for op in trace.ops.iter() {
        buffer.push(resolve_op(*op, &mut current, &mut next));
        if buffer.len() == spill::block_ops() {
            spill.flush(&mut buffer)?;
        }
    }
    spill.finish(&mut buffer)
}

/// Undo [`resolve`] (the recorded order is kept): the recorded slot of every
/// weight op back in place, the ops back in the trace.
fn restore(trace: &mut Trace, mut resolved: OpStore, program: &Program) {
    if let OpStore::Memory(ops) = &mut resolved
        && matches!(trace.ops, OpStore::Memory(_))
        && trace.ops.is_empty()
    {
        let mut ops = std::mem::take(ops);
        for op in ops.iter_mut() {
            if matches!(
                op.tag(),
                OpTag::Init | OpTag::New | OpTag::Add | OpTag::Pop | OpTag::Cancel
            ) {
                *op = Op::new(op.tag(), program.slots[op.slot()], op.coefficient());
            }
        }
        trace.ops = OpStore::Memory(ops);
    }
    // a mapped trace was never changed: its resolved copy is dropped here
}

/// The body ops of step `step` (after its `Pop`, before the next one).
#[inline]
fn body<'o>(ops: &'o [Op], pops: &[u64], step: usize) -> &'o [Op] {
    let start = pops[step] as usize + 1;
    let end = pops.get(step + 1).map_or(ops.len(), |&p| p as usize);
    &ops[start..end]
}

/// The steps in `policy`'s order (Kahn's algorithm) and its peak of live
/// slots (a slot taken at an instance's first write, given back at its
/// `Pop`, or after the last write of a cancelled instance).
fn order(ops: &[Op], program: &Program, policy: Policy) -> (Vec<u32>, usize) {
    let instances = program.writes.len();
    let mut remaining = program.writes.clone();
    let mut born = vec![false; instances];
    let mut ready: BinaryHeap<Reverse<(u64, u32)>> = BinaryHeap::new();
    let mut tick = 0u64;
    let (mut live, mut peak) = (0usize, 0usize);
    let mut push = |ready: &mut BinaryHeap<Reverse<(u64, u32)>>, instance: usize| {
        let step = program.ends[instance] as usize;
        ready.push(Reverse((
            policy.key(program.births[step], tick),
            instance as u32,
        )));
        tick += 1;
    };
    let prologue = &ops[..program.prologue];
    for op in prologue.iter().filter(|op| op.tag() == OpTag::Init) {
        born[op.slot()] = true;
        live += 1;
    }
    peak = peak.max(live);
    for op in prologue.iter().filter(|op| op.tag() == OpTag::Init) {
        let instance = op.slot();
        if remaining[instance] == 0 {
            match program.ends[instance] {
                OPEN => {}
                CANCELLED => live -= 1,
                _ => push(&mut ready, instance),
            }
        }
    }
    let mut steps = Vec::with_capacity(program.pops.len());
    while let Some(Reverse((_, instance))) = ready.pop() {
        let step = program.ends[instance as usize];
        steps.push(step);
        live -= 1;
        for op in body(ops, &program.pops, step as usize) {
            if !matches!(op.tag(), OpTag::New | OpTag::Add) {
                continue;
            }
            let child = op.slot();
            if !std::mem::replace(&mut born[child], true) {
                live += 1;
                peak = peak.max(live);
            }
            remaining[child] -= 1;
            if remaining[child] == 0 {
                match program.ends[child] {
                    OPEN => {}
                    CANCELLED => live -= 1,
                    _ => push(&mut ready, child),
                }
            }
        }
    }
    (steps, peak)
}

/// The emitted program: in memory, or flushed to a spill file when the
/// recorded one was mapped (or a spill directory is set).
struct Output {
    ops: Vec<Op>,
    spill: Option<Spill>,
}

impl Output {
    #[inline]
    fn push(&mut self, op: Op) -> Result<(), ReductionError> {
        self.ops.push(op);
        if let Some(spill) = &mut self.spill
            && self.ops.len() == spill::block_ops()
        {
            spill.flush(&mut self.ops)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<OpStore, ReductionError> {
        match self.spill.take() {
            Some(spill) => spill.finish(&mut self.ops),
            None => Ok(OpStore::Memory(std::mem::take(&mut self.ops))),
        }
    }
}

/// Fresh slots: the lowest free one first, which keeps the live rows in
/// the low part of the table (micro-benchmark on p55's b012 program, 20
/// points: 2.65-2.69 ns per op per point, against 2.91-2.95 for the most
/// recently freed slot first and 2.15 for the recorded program). The peak
/// does not depend on which free slot is taken.
struct Slots {
    free: BinaryHeap<Reverse<u32>>,
    next: u32,
}

impl Slots {
    fn take(&mut self) -> u32 {
        match self.free.pop() {
            Some(Reverse(slot)) => slot,
            None => {
                self.next += 1;
                self.next - 1
            }
        }
    }

    fn give(&mut self, slot: u32) {
        self.free.push(Reverse(slot));
    }
}

/// Emit the resolved program `ops` with its steps in the order `steps`
/// into `trace` (ops, slots, polynomial numbering).
fn emit(
    trace: &mut Trace,
    ops: &[Op],
    program: &Program,
    steps: &[u32],
    spill_dir: Option<std::path::PathBuf>,
) -> Result<(), ReductionError> {
    let mut remaining = program.writes.clone();
    let mut slot_of = vec![NONE; program.writes.len()];
    let mut slots = Slots {
        free: BinaryHeap::new(),
        next: 0,
    };
    let mut terminal_written = vec![false; trace.terminal_slots];
    let mut polynomial_of = vec![NONE; trace.polynomials.len()];
    let mut polynomial_order: Vec<u32> = Vec::with_capacity(trace.polynomials.len());
    let mut out = Output {
        ops: Vec::with_capacity(if spill_dir.is_some() {
            spill::block_ops()
        } else {
            ops.len()
        }),
        spill: spill_dir.map(Spill::create).transpose()?,
    };
    let mut renumber = |reference: CoefRef| -> CoefRef {
        if reference.is_constant() {
            return reference;
        }
        let old = reference.index();
        if polynomial_of[old] == NONE {
            polynomial_of[old] = polynomial_order.len() as u32;
            polynomial_order.push(old as u32);
        }
        CoefRef(polynomial_of[old])
    };
    let cancel = |slot: u32| Op::new(OpTag::Cancel, slot, CoefRef(CONSTANT_FLAG));
    // The prologue: the Init ops in order, then the Cancels of inputs
    // without writes; TermCancels end the program.
    let prologue = &ops[..program.prologue];
    for op in prologue.iter().filter(|op| op.tag() == OpTag::Init) {
        let slot = slots.take();
        slot_of[op.slot()] = slot;
        out.push(Op::new(OpTag::Init, slot, renumber(op.coefficient())))?;
    }
    for op in prologue.iter().filter(|op| op.tag() == OpTag::Init) {
        let instance = op.slot();
        if remaining[instance] == 0 && program.ends[instance] == CANCELLED {
            out.push(cancel(slot_of[instance]))?;
            slots.give(slot_of[instance]);
        }
    }
    for &step in steps {
        let pop = ops[program.pops[step as usize] as usize];
        let slot = slot_of[pop.slot()];
        out.push(Op::new(OpTag::Pop, slot, CoefRef(CONSTANT_FLAG)))?;
        // The popped weight is copied into the active one: its slot is free
        // for the step's own children.
        slots.give(slot);
        for op in body(ops, &program.pops, step as usize) {
            match op.tag() {
                OpTag::New | OpTag::Add => {
                    let child = op.slot();
                    let coefficient = renumber(op.coefficient());
                    if slot_of[child] == NONE {
                        let slot = slots.take();
                        slot_of[child] = slot;
                        out.push(Op::new(OpTag::New, slot, coefficient))?;
                    } else {
                        out.push(Op::new(OpTag::Add, slot_of[child], coefficient))?;
                    }
                    remaining[child] -= 1;
                    if remaining[child] == 0 && program.ends[child] == CANCELLED {
                        out.push(cancel(slot_of[child]))?;
                        slots.give(slot_of[child]);
                    }
                }
                OpTag::TermNew | OpTag::TermAdd => {
                    let terminal = op.slot();
                    let tag = if std::mem::replace(&mut terminal_written[terminal], true) {
                        OpTag::TermAdd
                    } else {
                        OpTag::TermNew
                    };
                    out.push(Op::new(tag, terminal as u32, renumber(op.coefficient())))?;
                }
                // Cancels follow their instance's last write, TermCancels end
                // the program; an Init only starts it (validated).
                _ => {}
            }
        }
    }
    for op in ops.iter().filter(|op| op.tag() == OpTag::TermCancel) {
        out.push(*op)?;
    }
    // Polynomials no op references keep their relative order at the end.
    for (old, new) in polynomial_of.iter_mut().enumerate() {
        if *new == NONE {
            *new = polynomial_order.len() as u32;
            polynomial_order.push(old as u32);
        }
    }
    // The dense table in the new order, through its accessors only: every
    // polynomial comes back as it was pushed (escaped integers included).
    // The old table is dropped after the copy (twice the table, once per
    // trace); the new one gives back the capacity its appends left over, as
    // the recorder's does.
    let old = std::mem::take(&mut trace.polynomials);
    let mut table = DenseTable::with_capacity(polynomial_order.len());
    for &p in &polynomial_order {
        table.push(&old.dense(p as usize));
    }
    drop(old);
    table.shrink_to_fit();
    trace.polynomials = table;
    trace.ops = out.finish()?;
    trace.slots = slots.next as usize;
    // Positions of the recorded order (diagnostics only).
    trace.phase_starts.clear();
    trace.window = Default::default();
    Ok(())
}

/// Reorder `trace` for the sampled replay (see the module docs). `None` when
/// disabled or when the ops are not a program of key instances; otherwise
/// what was found, with `chosen: None` when the recorded order is kept.
pub(super) fn reorder_for_replay(trace: &mut Trace) -> Result<Option<Reordered>, ReductionError> {
    if !enabled() {
        return Ok(None);
    }
    reorder_with(trace, &[Policy::FewestBirths, Policy::B012])
}

fn reorder_with(
    trace: &mut Trace,
    policies: &[Policy],
) -> Result<Option<Reordered>, ReductionError> {
    if trace.ops.is_empty() {
        return Ok(None);
    }
    let started = Instant::now();
    let Some(program) = validate(&trace.ops, trace.slots, trace.terminal_slots) else {
        return Ok(None);
    };
    if program.pops.is_empty() {
        return Ok(None);
    }
    let spill_dir = mapped_dir(&trace.ops).or_else(spill::spill_dir);
    let resolved = resolve(trace)?;
    let mut best: Option<(Policy, Vec<u32>, usize)> = None;
    let mut candidates = Vec::new();
    for &policy in policies {
        let (steps, peak) = order(&resolved, &program, policy);
        if steps.len() != program.pops.len() {
            restore(trace, resolved, &program);
            return Err(error(format!(
                "a step order reached {} of {} steps of a validated program",
                steps.len(),
                program.pops.len()
            )));
        }
        candidates.push((policy, peak));
        if best.as_ref().is_none_or(|(_, _, best)| peak < *best) {
            best = Some((policy, steps, peak));
        }
    }
    let slots_before = trace.slots;
    let mut reordered = Reordered {
        chosen: None,
        recorded: program.peak,
        candidates,
        slots_before,
        slots_after: slots_before,
        instances: program.writes.len(),
        steps: program.pops.len(),
        seconds: 0.0,
    };
    match best {
        Some((policy, steps, peak)) if (peak as f64) < ADOPT_BELOW * program.peak as f64 => {
            emit(trace, &resolved, &program, &steps, spill_dir)?;
            reordered.chosen = Some(policy);
            reordered.slots_after = trace.slots;
        }
        _ => restore(trace, resolved, &program),
    }
    reordered.seconds = started.elapsed().as_secs_f64();
    Ok(Some(reordered))
}

#[cfg(test)]
mod tests {
    use rand::{Rng, SeedableRng, rngs::StdRng};
    use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
    use symbolica::prelude::Integer;

    use super::super::field::DenseRational;
    use super::super::replay::replay;
    use super::*;

    fn constant(index: u32) -> CoefRef {
        CoefRef(index | CONSTANT_FLAG)
    }

    /// A program as the recorder makes one: keys popped in some order
    /// (here: random), children written into free slots (`New`) or merged
    /// into pending keys (`Add`), terminal writes, erased keys (+c then -c,
    /// then `Cancel`), slots freed after their step.
    fn recorded(seed: u64, steps: usize, polynomials: usize) -> Trace {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut ops = vec![Op::new(OpTag::Init, 0, constant(0))];
        let mut pending: Vec<u32> = vec![0];
        let mut free: Vec<u32> = vec![];
        let mut next = 1u32;
        let terminals = 4;
        let mut written = vec![false; terminals];
        fn take(free: &mut Vec<u32>, next: &mut u32) -> u32 {
            free.pop().unwrap_or_else(|| {
                *next += 1;
                *next - 1
            })
        }
        for _ in 0..steps {
            if pending.is_empty() {
                break;
            }
            let at = rng.random_range(0..pending.len());
            let popped = pending.swap_remove(at);
            ops.push(Op::new(OpTag::Pop, popped, constant(0)));
            for _ in 0..rng.random_range(1..5) {
                let reference = if rng.random_range(0..4) == 0 {
                    constant(rng.random_range(0..3))
                } else {
                    CoefRef(rng.random_range(0..polynomials as u32))
                };
                match rng.random_range(0..10) {
                    0..=3 if pending.len() < 40 => {
                        let slot = take(&mut free, &mut next);
                        ops.push(Op::new(OpTag::New, slot, reference));
                        pending.push(slot);
                    }
                    4..=6 if !pending.is_empty() => {
                        let slot = pending[rng.random_range(0..pending.len())];
                        ops.push(Op::new(OpTag::Add, slot, reference));
                    }
                    7 => {
                        // an erased key: x = A c - A c, checked zero
                        let slot = take(&mut free, &mut next);
                        ops.push(Op::new(OpTag::New, slot, constant(1)));
                        ops.push(Op::new(OpTag::Add, slot, constant(2)));
                        ops.push(Op::new(OpTag::Cancel, slot, constant(0)));
                        free.push(slot);
                    }
                    _ => {
                        let t = rng.random_range(0..terminals);
                        let tag = if std::mem::replace(&mut written[t], true) {
                            OpTag::TermAdd
                        } else {
                            OpTag::TermNew
                        };
                        ops.push(Op::new(tag, t as u32, reference));
                    }
                }
            }
            free.push(popped);
        }
        let slots = next as usize;
        let dense = |n: &[i64], d: &[i64]| DenseRational {
            numerator: n.iter().map(|&c| Integer::from(c)).collect(),
            denominator: d.iter().map(|&c| Integer::from(c)).collect(),
        };
        Trace {
            ops: ops.into(),
            constants: vec![
                (Integer::one(), Integer::one()),
                (Integer::from(3), Integer::from(7)),
                (Integer::from(-3), Integer::from(7)),
            ],
            polynomials: (0..polynomials as i64)
                .map(|k| dense(&[k % 5 - 2, 1, k % 3], &[-(k % 40) - 3, 1]))
                .collect::<Vec<_>>()
                .into(),
            slots,
            terminal_slots: terminals,
            phase_starts: vec![],
            window: Default::default(),
        }
    }

    fn copy(trace: &Trace) -> Trace {
        Trace {
            ops: trace.ops.to_vec().into(),
            constants: trace.constants.clone(),
            polynomials: trace.polynomials.clone(),
            slots: trace.slots,
            terminal_slots: trace.terminal_slots,
            phase_starts: vec![],
            window: Default::default(),
        }
    }

    /// `trace` with its steps in `policy`'s order, whatever its peak; the
    /// simulated peak.
    fn forced(trace: &mut Trace, policy: Policy) -> usize {
        let program = validate(&trace.ops, trace.slots, trace.terminal_slots).expect("a program");
        let resolved = resolve(trace).unwrap();
        let (steps, peak) = order(&resolved, &program, policy);
        assert_eq!(steps.len(), program.pops.len());
        emit(trace, &resolved, &program, &steps, None).unwrap();
        peak
    }

    /// Every policy's program replays to the same field elements at every
    /// point (good and bad), with the same mask and Cancel checks, keeps the
    /// slot discipline, numbers the polynomials in first-use order, and
    /// needs the simulated peak of slots.
    #[test]
    fn a_reordered_program_replays_to_the_same_values() {
        let field = Zp64::new(1_000_000_007);
        for (seed, policy) in (0..20).zip([Policy::FewestBirths, Policy::B012].into_iter().cycle())
        {
            let original = recorded(seed, 400 + 37 * seed as usize, 300);
            let mut reordered = copy(&original);
            let peak = forced(&mut reordered, policy);
            assert_eq!(peak, reordered.slots, "seed {seed}");
            assert_eq!(reordered.ops.len(), original.ops.len());
            assert_eq!(reordered.slot_discipline(&[0, 1, 2, 3]), Ok(()));
            // first-use order: the coefficient window is the identity
            let mut seen = 0usize;
            for op in reordered.ops.iter() {
                if !matches!(op.tag(), OpTag::Pop | OpTag::Cancel | OpTag::TermCancel)
                    && !op.coefficient().is_constant()
                {
                    assert!(op.coefficient().index() <= seen);
                    seen = seen.max(op.coefficient().index() + 1);
                }
            }
            for points in [(2..14).collect::<Vec<u64>>(), vec![5, 40, 41, 43, 1000]] {
                let points: Vec<_> = points.iter().map(|&x| field.to_element(x)).collect();
                match (
                    replay(&original, &field, &points),
                    replay(&reordered, &field, &points),
                ) {
                    (Ok(a), Ok(b)) => {
                        assert_eq!(a.values, b.values, "seed {seed}");
                        assert_eq!(a.good, b.good);
                        assert_eq!(a.cancel_checks, b.cancel_checks);
                    }
                    _ => panic!("seed {seed}: a replay failed"),
                }
            }
        }
    }

    /// The recorded order is kept (and the ops restored exactly) when no
    /// policy is better; a better policy is adopted.
    #[test]
    fn the_recorded_order_is_kept_unless_a_policy_needs_fewer_slots() {
        for seed in 0..10 {
            let original = recorded(seed, 300, 50);
            let mut trace = copy(&original);
            let found = reorder_with(&mut trace, &[Policy::FewestBirths, Policy::B012])
                .unwrap()
                .expect("a program");
            let best = found
                .candidates
                .iter()
                .map(|&(_, peak)| peak)
                .min()
                .unwrap();
            match found.chosen {
                None => {
                    assert!(best as f64 >= ADOPT_BELOW * found.recorded as f64);
                    let ops = |t: &Trace| {
                        t.ops
                            .iter()
                            .map(|op| op.raw())
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(ops(&trace), ops(&original));
                    assert_eq!(trace.slots, original.slots);
                }
                Some(_) => {
                    assert_eq!(trace.slots, best);
                    assert!(trace.slots < found.recorded);
                }
            }
        }
    }

    /// A program the recorder cannot make keeps its order.
    #[test]
    fn a_program_outside_the_discipline_is_left_as_recorded() {
        let mut trace = recorded(1, 50, 10);
        // an Add to a slot that no key occupies
        let free_slot = trace.slots as u32;
        trace.slots += 1;
        trace
            .ops
            .to_mut()
            .push(Op::new(OpTag::Add, free_slot, constant(0)));
        let before: Vec<(OpTag, usize)> =
            trace.ops.iter().map(|op| (op.tag(), op.slot())).collect();
        assert!(
            reorder_with(&mut trace, &[Policy::FewestBirths, Policy::B012])
                .unwrap()
                .is_none()
        );
        let after: Vec<(OpTag, usize)> = trace.ops.iter().map(|op| (op.tag(), op.slot())).collect();
        assert_eq!(before, after);
    }
}
