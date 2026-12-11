//! The target-block elimination with rows reduced ahead on the caller's
//! threads.
//!
//! This is Symbolica's `SparseRowReducer::add_row` forward solve with a full
//! `L` (`LuLMode::Full`), row after row, with the same field operations in
//! the same order on every entry, so it yields the same pivots, `L` and `U`.
//! What a row needs is known before it is its turn: it eliminates, left to
//! right, each touched column that is the pivot of an earlier row, with that
//! row's normalized `U` row, and its own pivot is its first nonzero column
//! that is no earlier row's pivot. So a row is reduced ahead with the `U`
//! rows already normalized until it meets a column whose pivot is not yet
//! decided (or whose `U` row is not yet normalized), and parks there.
//!
//! Pivots are decided strictly in row order: only the thread holding row r
//! after every earlier row is decided ("the critical row") may treat a
//! column without a pivot as r's own, take the direct path for a row whose
//! first column has no pivot, or report r as dependent. It publishes r's
//! pivot before normalizing r's `U` row, so the next rows proceed meanwhile.
//! Several threads ("lanes") take the critical row first and otherwise
//! reduce the next rows ahead; a lane waits only for a decision or a `U` row
//! that a running lane is computing. Which lane did what never changes a
//! value, so the result does not depend on thread timing.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use symbolica::domains::Field;
use symbolica::tensors::sparse::SparseMatrix;

use crate::solver::inner;

const NONE: u32 = u32::MAX;

/// How far ahead of the critical row lanes reduce rows.
const WINDOW: usize = 64;

/// How long a lane with nothing to do sleeps at most before looking again
/// (it is woken by every decision, normalized row and parked row).
const IDLE: Duration = Duration::from_millis(2);

/// How a block elimination ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    /// Every wanted pivot was found.
    Complete,
    /// Source row `row` (0-based) has no pivot in the block.
    Dependent { row: usize },
    /// The rows ran out first.
    Exhausted,
}

/// The decided rows of a block elimination: `L` (one row per decided source
/// row, as `SparseRowReducer` builds it) and each decided row's pivot.
pub(super) struct Eliminated<F: Field> {
    pub(super) lower: SparseMatrix<F>,
    pub(super) pivots: Vec<u32>,
    pub(super) end: End,
}

/// A row reduced part of the way, waiting at `blocker`.
struct Partial<E> {
    /// Touched entries not yet eliminated, by column.
    entries: BTreeMap<u32, E>,
    /// `L` entries so far: (U row, value eliminated).
    lower: Vec<(u32, E)>,
    started: bool,
    /// The column it waits at, if any (none: dependent or not started).
    blocker: Option<u32>,
}

impl<E> Partial<E> {
    fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            lower: Vec::new(),
            started: false,
            blocker: None,
        }
    }
}

enum Slot<E> {
    Fresh,
    Busy,
    Parked(Partial<E>),
    Settled,
}

/// What `advance` did with a row.
enum Step<E> {
    Parked(Partial<E>),
    Decided,
    Dependent,
}

struct Run<'a, F: Field> {
    field: &'a F,
    columns: usize,
    rows: &'a [(&'a [F::Element], &'a [u32])],
    /// Whether a column is a wanted target pivot.
    target: &'a [bool],
    wanted: usize,
    /// Column -> the row whose pivot it is.
    pivots: Vec<AtomicU32>,
    /// Row -> its pivot column, once decided.
    pivot_of: Vec<AtomicU32>,
    upper: Vec<OnceLock<Vec<(u32, F::Element)>>>,
    lower: Vec<OnceLock<Vec<(u32, F::Element)>>>,
    slots: Vec<Mutex<Slot<F::Element>>>,
    /// Rows decided so far (a prefix).
    decided: AtomicUsize,
    hits: AtomicUsize,
    /// How it ended, and the rows in its result.
    end: Mutex<Option<(End, usize)>>,
    finished: AtomicBool,
    panicked: AtomicBool,
    /// Counts changes a lane may wait for.
    changed: (Mutex<u64>, Condvar),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl<F: Field> Run<'_, F>
where
    F: Sync,
    F::Element: Send + Sync,
{
    fn notify(&self) {
        *lock(&self.changed.0) += 1;
        self.changed.1.notify_all();
    }

    /// The change count, read before looking for something to do.
    fn seen(&self) -> u64 {
        *lock(&self.changed.0)
    }

    /// Wait for a change after `seen` (or at most `IDLE`).
    fn idle(&self, seen: u64) {
        let guard = lock(&self.changed.0);
        if *guard == seen && !self.finished.load(Ordering::Acquire) {
            let _ = self.changed.1.wait_timeout(guard, IDLE);
        }
    }

    /// End the run (the first end stands) with its first `rows` rows.
    fn finish(&self, end: End, rows: usize) {
        lock(&self.end).get_or_insert((end, rows));
        self.finished.store(true, Ordering::Release);
        self.notify();
    }

    /// Take row `row` unless another lane holds it or it is settled; a
    /// parked row only if it can move now (or it is the critical row).
    fn take(&self, row: usize, critical: bool) -> Option<Partial<F::Element>> {
        let mut slot = lock(&self.slots[row]);
        let partial = match std::mem::replace(&mut *slot, Slot::Busy) {
            Slot::Fresh => Partial::new(),
            Slot::Parked(partial) if critical || self.movable(&partial) => partial,
            other => {
                *slot = other;
                return None;
            }
        };
        Some(partial)
    }

    fn movable(&self, partial: &Partial<F::Element>) -> bool {
        partial.blocker.is_some_and(|column| {
            let owner = self.pivots[column as usize].load(Ordering::Acquire);
            owner != NONE && self.upper[owner as usize].get().is_some()
        })
    }

    fn lane(&self) {
        loop {
            let seen = self.seen();
            if self.finished.load(Ordering::Acquire) {
                return;
            }
            let critical = self.decided.load(Ordering::Acquire);
            if critical >= self.rows.len() {
                self.finish(End::Exhausted, critical);
                return;
            }
            if let Some(partial) = self.take(critical, true) {
                self.process(critical, partial);
                continue;
            }
            let ahead = (critical + 1..self.rows.len().min(critical + 1 + WINDOW))
                .find_map(|row| self.take(row, false).map(|partial| (row, partial)));
            match ahead {
                Some((row, partial)) => self.process(row, partial),
                None => self.idle(seen),
            }
        }
    }

    fn process(&self, row: usize, partial: Partial<F::Element>) {
        match catch_unwind(AssertUnwindSafe(|| self.advance(row, partial))) {
            Ok(Step::Parked(partial)) => {
                *lock(&self.slots[row]) = Slot::Parked(partial);
                self.notify();
            }
            Ok(Step::Decided) => *lock(&self.slots[row]) = Slot::Settled,
            Ok(Step::Dependent) => {
                *lock(&self.slots[row]) = Slot::Settled;
                self.finish(End::Dependent { row }, row);
            }
            Err(_) => {
                // The caller lifts with Symbolica's reducer instead.
                self.panicked.store(true, Ordering::Release);
                self.finish(End::Exhausted, 0);
            }
        }
    }

    /// Whether `row` is the critical row: every earlier row is decided and
    /// the run has not ended. `decide` ends a complete run before it counts
    /// the last row as decided, so the row after it is never critical (it
    /// may be a row Symbolica's reducer never reads, such as one with a zero
    /// leading entry).
    fn critical(&self, row: usize) -> bool {
        self.decided.load(Ordering::Acquire) == row && !self.finished.load(Ordering::Acquire)
    }

    /// Reduce `row` as far as it can go now: to its pivot if it is the
    /// critical row, else to the first column it must wait at.
    fn advance(&self, row: usize, mut partial: Partial<F::Element>) -> Step<F::Element> {
        let field = self.field;
        let (values, ids) = self.rows[row];
        if !partial.started {
            // `SparseRowReducer::forward_solve_row`: a full-rank reducer or
            // an empty row adds nothing.
            if row >= self.columns || ids.is_empty() {
                if self.critical(row) {
                    return Step::Dependent;
                }
                return Step::Parked(partial);
            }
            let first = ids[0];
            // Only a critical row may read a missing pivot as final; it
            // looks again after `critical`, which makes every earlier
            // row's pivot visible.
            let unclaimed = || self.pivots[first as usize].load(Ordering::Acquire) == NONE;
            if unclaimed() && !(self.critical(row) && unclaimed()) {
                partial.blocker = Some(first);
                return Step::Parked(partial);
            }
            if unclaimed() {
                // The direct path: copy the row, normalized.
                let leading = &values[0];
                let inverse = field.inv(leading);
                self.decide(row, first, vec![(row as u32, leading.clone())]);
                let upper = if field.is_one(&inverse) {
                    ids.iter().copied().zip(values.iter().cloned()).collect()
                } else {
                    ids.iter()
                        .copied()
                        .zip(values.iter().map(|value| field.mul(value, &inverse)))
                        .collect()
                };
                self.publish(row, upper);
                return Step::Decided;
            }
            partial.entries = ids.iter().copied().zip(values.iter().cloned()).collect();
            partial.started = true;
        }
        partial.blocker = None;
        loop {
            let Some((&column, value)) = partial.entries.first_key_value() else {
                if self.critical(row) {
                    return Step::Dependent;
                }
                return Step::Parked(partial);
            };
            if field.is_zero(value) {
                partial.entries.remove(&column);
                continue;
            }
            let mut owner = self.pivots[column as usize].load(Ordering::Acquire);
            if owner == NONE {
                if !self.critical(row) {
                    partial.blocker = Some(column);
                    return Step::Parked(partial);
                }
                // Critical: every earlier row's pivot is now visible.
                owner = self.pivots[column as usize].load(Ordering::Acquire);
            }
            if owner == NONE {
                // Its own pivot.
                let leading = partial.entries.remove(&column).expect("first entry");
                let mut lower = std::mem::take(&mut partial.lower);
                lower.push((row as u32, leading.clone()));
                self.decide(row, column, lower);
                let inverse = field.inv(&leading);
                let mut upper = Vec::with_capacity(partial.entries.len() + 1);
                upper.push((
                    column,
                    if field.is_one(&inverse) {
                        leading
                    } else {
                        field.mul(&inverse, &leading)
                    },
                ));
                for (entry, value) in std::mem::take(&mut partial.entries) {
                    if !field.is_zero(&value) {
                        upper.push((
                            entry,
                            if field.is_one(&inverse) {
                                value
                            } else {
                                field.mul(&inverse, &value)
                            },
                        ));
                    }
                }
                self.publish(row, upper);
                return Step::Decided;
            }
            let pivot_row = loop {
                let seen = self.seen();
                if let Some(upper) = self.upper[owner as usize].get() {
                    break upper;
                }
                if !self.critical(row) || self.finished.load(Ordering::Acquire) {
                    partial.blocker = Some(column);
                    return Step::Parked(partial);
                }
                // A running lane is normalizing it.
                self.idle(seen);
            };
            let pivot_value = partial.entries.remove(&column).expect("first entry");
            let beta = field.neg(pivot_value.clone());
            // The pivot column itself becomes zero and untouched.
            for (entry, value) in pivot_row.iter().skip(1) {
                let slot = partial
                    .entries
                    .entry(*entry)
                    .or_insert_with(|| field.zero());
                *slot = field.add(&field.mul(&beta, value), &*slot);
            }
            partial.lower.push((owner, pivot_value));
        }
    }

    /// Publish `row`'s pivot and `L` row: later rows may use the pivot (and
    /// wait for the `U` row) from here on. The last wanted pivot ends the run
    /// with this row before a later row can be decided.
    fn decide(&self, row: usize, column: u32, lower: Vec<(u32, F::Element)>) {
        let _ = self.lower[row].set(lower);
        self.pivot_of[row].store(column, Ordering::Release);
        self.pivots[column as usize].store(row as u32, Ordering::Release);
        if self.target.get(column as usize).copied().unwrap_or(false)
            && self.hits.fetch_add(1, Ordering::AcqRel) + 1 == self.wanted
        {
            self.finish(End::Complete, row + 1);
        }
        self.decided.store(row + 1, Ordering::Release);
        self.notify();
    }

    fn publish(&self, row: usize, upper: Vec<(u32, F::Element)>) {
        let _ = self.upper[row].set(upper);
        self.notify();
    }
}

/// Eliminate the block `rows` (each the values and columns of a source row's
/// terms up to the last target column) in order until every column marked in
/// `target` is a pivot, `wanted` of them, a row has no pivot, or the rows
/// run out. Up to `lanes` lanes run as items of the caller's inner map if
/// `offer` holds. `None` if a native operation panicked, or a row's columns
/// are not strictly increasing (which the reducer's scan assumes): the caller
/// then eliminates with Symbolica's reducer.
pub(super) fn eliminate<F>(
    field: &F,
    columns: u32,
    rows: &[(&[F::Element], &[u32])],
    target: &[bool],
    wanted: usize,
    lanes: usize,
    offer: bool,
) -> Option<Eliminated<F>>
where
    F: Field + Sync,
    F::Element: Send + Sync,
{
    if rows
        .iter()
        .any(|(values, ids)| values.len() != ids.len() || ids.windows(2).any(|w| w[0] >= w[1]))
    {
        return None;
    }
    let run = Run {
        field,
        columns: columns as usize,
        rows,
        target,
        wanted,
        pivots: (0..columns).map(|_| AtomicU32::new(NONE)).collect(),
        pivot_of: rows.iter().map(|_| AtomicU32::new(NONE)).collect(),
        upper: rows.iter().map(|_| OnceLock::new()).collect(),
        lower: rows.iter().map(|_| OnceLock::new()).collect(),
        slots: rows.iter().map(|_| Mutex::new(Slot::Fresh)).collect(),
        decided: AtomicUsize::new(0),
        hits: AtomicUsize::new(0),
        end: Mutex::new(None),
        finished: AtomicBool::new(false),
        panicked: AtomicBool::new(false),
        changed: (Mutex::new(0), Condvar::new()),
    };
    if wanted == 0 {
        run.finish(End::Complete, 0);
    }
    inner::map_inner_if(offer, lanes.max(1), |_| run.lane());
    if run.panicked.load(Ordering::Acquire) {
        return None;
    }
    // The result is the rows before the end: up to the last wanted pivot, up
    // to the dependent row, or every row. Each of them is decided (a row is
    // decided only after every earlier one), whichever lane decided it.
    let (end, decided) = lock(&run.end).expect("a finished elimination has an end");
    let mut lower = SparseMatrix::new(0, decided as u32, field.clone());
    let mut pivots = Vec::with_capacity(decided);
    for row in 0..decided {
        let entries = run.lower[row].get().expect("a decided row has its L row");
        lower.add_row(
            entries.iter().map(|(_, value)| value.clone()).collect(),
            entries.iter().map(|(column, _)| *column).collect(),
        );
        pivots.push(run.pivot_of[row].load(Ordering::Acquire));
    }
    Some(Eliminated { lower, pivots, end })
}

#[cfg(test)]
mod tests;
