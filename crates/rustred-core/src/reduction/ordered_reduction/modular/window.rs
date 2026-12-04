//! memlow2 (A): the windowed coefficient table of the sampled replay.
//!
//! The sampled replay used to evaluate EVERY polynomial coefficient of the
//! trace at every point of a batch before its op loop (`polynomials × width`
//! values, plus an inverse table of the same size while filling). A
//! polynomial is needed only between its first and its last use, and few are
//! live at once (p55: at most 562,841 of 5,409,583, 40,239 at the slot peak).
//! The [`Window`] plan, made once per trace by one pass over the ops, gives
//! every polynomial a row of a much smaller table; a batch evaluates the
//! polynomials in chunks of [`CHUNK`] (one batched inversion each) at the first
//! use of the chunk, in first-use order, into their rows, and a row is reused
//! once its polynomial has had its last use.
//!
//! Every polynomial is still evaluated exactly once per batch, from the same
//! reduced integers by the same Horner scheme, and divided by the field
//! inverse of its denominator: the same field elements as the full table
//! (the inverse of a nonzero element does not depend on how the inversion is
//! batched; a zero denominator leaves the value 0 and marks the point bad in
//! both). The replay defers its Cancel verdicts to the end of the batch,
//! because a point can now become bad after a Cancel has read it
//! (`replay.rs`).
use std::cmp::Reverse;
use std::collections::BinaryHeap;

use super::{OpTag, Trace};

/// Polynomials evaluated together, with one batched field inversion: a
/// chunk's rows are live from the first use of its first member, so a larger
/// chunk adds up to `CHUNK` rows to the table; a smaller one adds inversions
/// (one per chunk and batch, ~1 µs each).
pub(super) const CHUNK: usize = 256;

const NONE: u64 = u64::MAX;

/// The row of every polynomial in the batch value tables, and the order in
/// which a batch evaluates them.
pub(super) struct Window {
    /// Row of every polynomial (`u32::MAX`: no op references it).
    rows: Vec<u32>,
    /// Polynomials in evaluation order (by first use, the referenced ones
    /// first), when that order is not `0, 1, 2, ...` (the recorder numbers
    /// polynomials at their first use, so it normally is).
    order: Option<Vec<u32>>,
    /// The position of every polynomial in `order` (with `order`).
    position: Option<Vec<u32>>,
    /// Polynomials referenced by an op: a prefix of the order.
    referenced: usize,
    /// Rows of a batch value table.
    row_count: usize,
    /// Ops and polynomial references of the trace the plan was made for
    /// (checked by every replay: the plan must never be stale).
    ops: usize,
    references: u64,
}

impl Window {
    /// Plan the rows of `trace`'s polynomials (one pass over its ops).
    pub(super) fn plan(trace: &Trace) -> Self {
        let count = trace.polynomials.len();
        let mut first = vec![NONE; count];
        let mut last = vec![NONE; count];
        let mut references = 0u64;
        for (index, op) in trace.ops.iter().enumerate() {
            if matches!(op.tag(), OpTag::Pop | OpTag::Cancel | OpTag::TermCancel)
                || op.coefficient().is_constant()
            {
                continue;
            }
            let polynomial = op.coefficient().index();
            if first[polynomial] == NONE {
                first[polynomial] = index as u64;
            }
            last[polynomial] = index as u64;
            references += 1;
        }
        let referenced = first.iter().filter(|&&f| f != NONE).count();
        // Identity order: the referenced polynomials are 0..referenced, in
        // increasing first use.
        let identity = first[..referenced].windows(2).all(|pair| pair[0] < pair[1])
            && first[..referenced].iter().all(|&f| f != NONE);
        let order: Option<Vec<u32>> = (!identity).then(|| {
            let mut order: Vec<u32> = (0..count as u32).collect();
            // Referenced by first use, then the others by index.
            order.sort_unstable_by_key(|&p| (first[p as usize], p));
            order
        });
        let at = |k: usize| order.as_ref().map_or(k, |order| order[k] as usize);
        let mut rows = vec![u32::MAX; count];
        let mut ends: BinaryHeap<Reverse<(u64, u32)>> = BinaryHeap::new();
        let mut free: Vec<u32> = Vec::new();
        let mut row_count = 0u32;
        for start in (0..referenced).step_by(CHUNK) {
            // The chunk is evaluated at its first member's first use, BEFORE
            // that op runs; a row whose polynomial was last used before then
            // is free (an op references one coefficient, so no polynomial of
            // an earlier chunk has its last use at that very op).
            let begins = first[at(start)];
            while let Some(&Reverse((end, row))) = ends.peek()
                && end < begins
            {
                ends.pop();
                free.push(row);
            }
            for k in start..(start + CHUNK).min(referenced) {
                let polynomial = at(k);
                let row = free.pop().unwrap_or_else(|| {
                    row_count += 1;
                    row_count - 1
                });
                rows[polynomial] = row;
                ends.push(Reverse((last[polynomial], row)));
            }
        }
        let position = order.as_ref().map(|order| {
            let mut position = vec![0u32; count];
            for (k, &p) in order.iter().enumerate() {
                position[p as usize] = k as u32;
            }
            position
        });
        Self {
            rows,
            order,
            position,
            referenced,
            row_count: row_count as usize,
            ops: trace.ops.len(),
            references,
        }
    }

    /// Rows of a batch value table.
    pub(super) fn row_count(&self) -> usize {
        self.row_count
    }

    /// Polynomials referenced by an op.
    pub(super) fn referenced(&self) -> usize {
        self.referenced
    }

    /// The polynomial at `position` of the evaluation order.
    #[inline]
    pub(super) fn polynomial(&self, position: usize) -> usize {
        self.order
            .as_ref()
            .map_or(position, |order| order[position] as usize)
    }

    /// The position of `polynomial` in the evaluation order.
    #[inline(always)]
    pub(super) fn position(&self, polynomial: usize) -> usize {
        self.position
            .as_ref()
            .map_or(polynomial, |position| position[polynomial] as usize)
    }

    /// The row of a referenced `polynomial`.
    #[inline(always)]
    pub(super) fn row(&self, polynomial: usize) -> usize {
        self.rows[polynomial] as usize
    }

    /// The plan was made for a trace of `ops` ops (the replay also checks the
    /// polynomial references it met against [`Window::references`]).
    pub(super) fn ops(&self) -> usize {
        self.ops
    }

    pub(super) fn references(&self) -> u64 {
        self.references
    }
}

#[cfg(test)]
mod tests {
    use symbolica::prelude::Integer;

    use super::super::field::DenseRational;
    use super::super::{CONSTANT_FLAG, CoefRef, Op};
    use super::*;

    fn polynomial(index: u32) -> CoefRef {
        CoefRef(index)
    }

    fn trace(ops: Vec<Op>, polynomials: usize) -> Trace {
        Trace {
            ops: ops.into(),
            constants: vec![(Integer::one(), Integer::one())],
            polynomials: (0..polynomials)
                .map(|_| DenseRational {
                    numerator: vec![Integer::one()],
                    denominator: vec![Integer::from(-1i64), Integer::one()],
                })
                .collect::<Vec<_>>()
                .into(),
            slots: 1,
            terminal_slots: 1,
            phase_starts: vec![],
            window: Default::default(),
        }
    }

    /// No two polynomials whose live ranges (chunk start to last use)
    /// overlap share a row; rows are reused once free.
    #[test]
    fn rows_of_overlapping_polynomials_differ_and_free_rows_are_reused() {
        // 3 * CHUNK polynomials, each used twice: at 2k and at 2k + CHUNK + 1
        // (about CHUNK / 2 live at once), in first-use order.
        let n = 3 * CHUNK;
        let mut ops = vec![
            Op::new(OpTag::Init, 0, CoefRef(CONSTANT_FLAG)),
            Op::new(OpTag::Pop, 0, CoefRef(CONSTANT_FLAG)),
        ];
        let mut uses: Vec<(usize, u32)> = vec![];
        for k in 0..n {
            uses.push((2 * k, k as u32));
            uses.push((2 * k + CHUNK + 1, k as u32));
        }
        uses.sort();
        for (_, p) in &uses {
            ops.push(Op::new(OpTag::Add, 0, polynomial(*p)));
        }
        let trace = trace(ops.clone(), n);
        let window = Window::plan(&trace);
        assert!(window.order.is_none(), "first-use order is the identity");
        assert_eq!(window.referenced(), n);
        assert_eq!(window.references(), 2 * n as u64);
        // live ranges [chunk start, last use] in op indices
        let mut first = vec![usize::MAX; n];
        let mut last = vec![0; n];
        for (index, op) in ops.iter().enumerate().skip(2) {
            let p = op.coefficient().index();
            first[p] = first[p].min(index);
            last[p] = index;
        }
        let start = |p: usize| first[p - p % CHUNK];
        for a in 0..n {
            for b in a + 1..n {
                let overlap = start(a) <= last[b] && start(b) <= last[a];
                if overlap {
                    assert_ne!(window.row(a), window.row(b), "{a} {b}");
                }
            }
        }
        assert!(
            window.row_count() < n,
            "rows are reused: {}",
            window.row_count()
        );
        assert!(window.row_count() >= CHUNK);
    }

    /// Polynomials first used out of index order and unreferenced ones get
    /// an explicit order: referenced by first use, then the rest.
    #[test]
    fn an_order_other_than_the_numbering_is_kept() {
        let ops = vec![
            Op::new(OpTag::Init, 0, CoefRef(CONSTANT_FLAG)),
            Op::new(OpTag::Pop, 0, CoefRef(CONSTANT_FLAG)),
            Op::new(OpTag::Add, 0, polynomial(2)),
            Op::new(OpTag::Add, 0, polynomial(0)),
            Op::new(OpTag::TermAdd, 0, polynomial(2)),
        ];
        let window = Window::plan(&trace(ops, 4));
        assert_eq!(window.referenced(), 2);
        assert_eq!(
            (0..4).map(|k| window.polynomial(k)).collect::<Vec<_>>(),
            [2, 0, 1, 3]
        );
        assert_eq!(window.position(1), 2);
        assert_eq!(window.row_count(), 2);
    }
}
