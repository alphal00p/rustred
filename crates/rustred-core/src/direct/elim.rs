//! Sparse row echelon form modulo a prime, for one sector block.
//!
//! Columns are local ids; their order is given by a position table (larger = harder) that the caller may
//! recompute between rows when new columns appear, as long as the relative order of existing columns is kept (it
//! is: positions come from one fixed sort key). A row is reduced on its leading (hardest) column against the
//! existing pivot rows until its leading column has no pivot; it is then stored, normalised to a leading 1, as the
//! pivot row of that column. Each pivot row optionally records the pivot rows it was reduced with, so that the
//! ORIGINAL rows a back-substitution depends on can be recovered (`needed`).

use std::collections::BinaryHeap;

use super::{Fe, Fp};

pub(crate) struct Echelon {
    fp: Fp,
    /// Per column: pivot row + 1, 0 = no pivot.
    pivot_of: Vec<u32>,
    row_ptr: Vec<usize>,
    cols: Vec<u32>,
    vals: Vec<Fe>,
    /// Per pivot row: the caller's id of the original row.
    origin: Vec<u32>,
    track: bool,
    dep_ptr: Vec<usize>,
    deps: Vec<u32>,
    acc: Vec<Fe>,
    heap: BinaryHeap<(u32, u32)>,
    /// Multiply-adds of the forward elimination.
    pub(crate) ops: u64,
    /// Multiply-adds of back-substitutions.
    pub(crate) back_ops: u64,
    /// Rows that reduced to zero.
    pub(crate) dependent: u64,
}

impl Echelon {
    pub(crate) fn new(fp: Fp, track: bool) -> Self {
        Self {
            fp,
            pivot_of: Vec::new(),
            row_ptr: vec![0],
            cols: Vec::new(),
            vals: Vec::new(),
            origin: Vec::new(),
            track,
            dep_ptr: vec![0],
            deps: Vec::new(),
            acc: Vec::new(),
            heap: BinaryHeap::new(),
            ops: 0,
            back_ops: 0,
            dependent: 0,
        }
    }

    /// Make room for `ncols` columns.
    pub(crate) fn grow(&mut self, ncols: usize) {
        if self.pivot_of.len() < ncols {
            self.pivot_of.resize(ncols, 0);
            let z = self.fp.zero();
            self.acc.resize(ncols, z);
        }
    }

    pub(crate) fn pivots(&self) -> usize {
        self.row_ptr.len() - 1
    }

    /// Stored entries of all pivot rows.
    pub(crate) fn nnz(&self) -> usize {
        self.cols.len()
    }

    /// Original row id of pivot row `row`.
    pub(crate) fn origin(&self, row: usize) -> u32 {
        self.origin[row]
    }

    /// Leading column of pivot row `row`.
    pub(crate) fn lead(&self, row: usize) -> u32 {
        self.cols[self.row_ptr[row]]
    }

    #[inline]
    fn push_acc(&mut self, c: u32, v: Fe, pos: &[u32]) {
        let fp = &self.fp;
        let old = self.acc[c as usize];
        if fp.is_zero(old) {
            self.heap.push((pos[c as usize], c));
            self.acc[c as usize] = v;
        } else {
            self.acc[c as usize] = fp.add(old, v);
        }
    }

    /// acc -= a * (pivot row r without its lead).
    #[inline]
    fn axpy(&mut self, r: usize, a: Fe, pos: &[u32]) -> u64 {
        let (s, e) = (self.row_ptr[r], self.row_ptr[r + 1]);
        let na = self.fp.neg(a);
        for k in s + 1..e {
            let c2 = self.cols[k];
            let d = self.fp.mul(na, self.vals[k]);
            self.push_acc(c2, d, pos);
        }
        (e - s - 1) as u64
    }

    /// Reduce one row; store it as a pivot row and return its pivot column, or `None` when it is dependent.
    pub(crate) fn add(&mut self, origin: u32, entries: &[(u32, Fe)], pos: &[u32]) -> Option<u32> {
        for &(c, v) in entries {
            if !self.fp.is_zero(v) {
                self.push_acc(c, v, pos);
            }
        }
        let dep_start = self.deps.len();
        let mut last = u32::MAX;
        while let Some((_, c)) = self.heap.pop() {
            if c == last {
                continue;
            }
            last = c;
            let a = self.acc[c as usize];
            if self.fp.is_zero(a) {
                continue;
            }
            let p = self.pivot_of[c as usize];
            self.acc[c as usize] = self.fp.zero();
            if p != 0 {
                let r = (p - 1) as usize;
                self.ops += self.axpy(r, a, pos);
                if self.track {
                    self.deps.push(r as u32);
                }
                continue;
            }
            // new pivot row with lead c
            let inv = self.fp.inv(a);
            self.cols.push(c);
            self.vals.push(self.fp.one());
            while let Some((_, c2)) = self.heap.pop() {
                if c2 == last {
                    continue;
                }
                last = c2;
                let v = self.acc[c2 as usize];
                if !self.fp.is_zero(v) {
                    self.cols.push(c2);
                    self.vals.push(self.fp.mul(v, inv));
                    self.acc[c2 as usize] = self.fp.zero();
                }
            }
            self.row_ptr.push(self.cols.len());
            self.pivot_of[c as usize] = self.row_ptr.len() as u32 - 1;
            self.origin.push(origin);
            if self.track {
                self.dep_ptr.push(self.deps.len());
            }
            return Some(c);
        }
        self.deps.truncate(dep_start);
        self.dependent += 1;
        None
    }

    /// Back-substitute `col` through every pivot: the residual on non-pivot columns, as (column, coefficient), in
    /// order of decreasing position; the pivot rows used are appended to `visited`.
    pub(crate) fn back(
        &mut self,
        col: u32,
        pos: &[u32],
        mut visited: Option<&mut Vec<u32>>,
    ) -> Vec<(u32, Fe)> {
        let one = self.fp.one();
        self.push_acc(col, one, pos);
        let mut last = u32::MAX;
        let mut residual = Vec::new();
        while let Some((_, c)) = self.heap.pop() {
            if c == last {
                continue;
            }
            last = c;
            let a = self.acc[c as usize];
            if self.fp.is_zero(a) {
                continue;
            }
            self.acc[c as usize] = self.fp.zero();
            let p = self.pivot_of[c as usize];
            if p != 0 {
                let r = (p - 1) as usize;
                if let Some(v) = visited.as_deref_mut() {
                    v.push(r as u32);
                }
                self.back_ops += self.axpy(r, a, pos);
            } else {
                residual.push((c, a));
            }
        }
        residual
    }

    /// The pivot rows that `visited` depends on (closure over the recorded reductions), sorted.
    pub(crate) fn needed(&self, visited: &[u32]) -> Vec<u32> {
        assert!(self.track, "row dependencies were not tracked");
        let mut seen = vec![false; self.pivots()];
        let mut stack: Vec<u32> = Vec::new();
        for &r in visited {
            if !seen[r as usize] {
                seen[r as usize] = true;
                stack.push(r);
            }
        }
        while let Some(r) = stack.pop() {
            let r = r as usize;
            for &d in &self.deps[self.dep_ptr[r]..self.dep_ptr[r + 1]] {
                if !seen[d as usize] {
                    seen[d as usize] = true;
                    stack.push(d);
                }
            }
        }
        (0..self.pivots() as u32)
            .filter(|&r| seen[r as usize])
            .collect()
    }
}
