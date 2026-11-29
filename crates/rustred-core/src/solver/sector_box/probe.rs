//! The Zp probe compiler of the selected system: values of the requested
//! `(target, master)` coefficients at one parameter point modulo one prime.
//!
//! A probe replays the selected rows (re-instantiated from provenance, see
//! [`super::system`]) at a parameter point modulo a prime with the modular
//! pivot order prescribed: no pivot search, forward elimination along the
//! known pivots, back substitution restricted to the closure of the
//! requested integrals, and output of the `(target, master)` coefficients
//! only. This is the finite-field black box of Kira 2 (arXiv:2008.06494
//! §2.2: forward elimination, trimming, back substitution, requested master
//! coefficients only).
//!
//! The system is compiled once per prime ([`LaneRequest::compile`]): fixed
//! parameters are substituted, every coefficient becomes a sum over a shared
//! table of monomials in the free parameters, and constant denominators are
//! folded into the numerators. Probes then run in bunches of `K` points
//! sharing one traversal of the system (FireFly 2, arXiv:2004.01463 §3.1);
//! the sparsity pattern of a bunch is the union over its lanes, values are
//! exact per lane.
//!
//! Guard (per lane): every lane must reproduce the modular pivot of every
//! row and the modular master set. A lane that does not (a zero pivot, a
//! nonzero entry left of a prescribed pivot, a pole of an input
//! coefficient, a nonzero non-master coefficient) is reported as a
//! [`LaneFailure`] and its values must not be used. Zeros of denominators
//! of the reduction show up exactly as such failures.
//!
//! [`reference_probe`] computes the same values independently: Symbolica's
//! sparse row reducer with pivot search, the session's replay guard and the
//! modular pass's back substitution, with coefficients evaluated directly
//! from the exact rows. [`probe_explicit`] runs both at one explicit point
//! and refuses a disagreement.

use std::collections::HashMap;
use std::sync::Arc;

use symbolica::domains::RingOps;
use symbolica::domains::finite_field::{FiniteFieldCore, ToFiniteField, Zp64};
use symbolica::domains::rational::Rational;
use symbolica::prelude::{Integer, Ring};

use crate::algebra::reconstruct::rational_image;
use crate::algebra::{Coefficient, CoefficientPolynomial};

use super::super::discovery::ColumnComparator;
use super::super::{Integral, SolverError, Term};
use super::BoxPhase;
use super::rows::Zp;
use super::select::{Echelon, Replay, closure, reduced_rows};
use super::system::{ExactSystem, TargetRoute};

/// Why a lane of a bunch was discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LaneFailure {
    /// An input coefficient (or a fixed parameter) has a pole at the point.
    Pole,
    /// A prescribed pivot vanished.
    Pivot,
    /// A non-pivot column left of a prescribed pivot is nonzero.
    Structure,
    /// A candidate outside the modular master set has a nonzero coefficient.
    Master,
}

impl LaneFailure {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pole => "pole",
            Self::Pivot => "pivot",
            Self::Structure => "structure",
            Self::Master => "master",
        }
    }
}

/// The request of one materialisation or probe: the selected system, the
/// targets routed onto its columns and the parameter split.
pub(crate) struct LaneRequest<const N: usize> {
    pub system: Arc<ExactSystem<N>>,
    pub targets: Vec<[i16; N]>,
    pub routes: Vec<TargetRoute>,
    /// Fixed value of each family parameter, `None` for free parameters.
    pub fixed: Vec<Option<Rational>>,
}

impl<const N: usize> LaneRequest<N> {
    pub(crate) fn free(&self) -> Vec<usize> {
        (0..self.fixed.len())
            .filter(|&index| self.fixed[index].is_none())
            .collect()
    }

    /// Compile the system and the routes at `prime` with the fixed
    /// parameters substituted; `None` when a fixed value or a constant
    /// coefficient denominator vanishes modulo `prime`.
    pub(crate) fn compile(&self, prime: u64) -> Option<Compiled> {
        let field = Zp64::new(prime);
        let free = self.free();
        let mut fixed_values = Vec::with_capacity(self.fixed.len());
        for value in &self.fixed {
            fixed_values.push(match value {
                Some(value) => Some(rational_image(value, &field)?),
                None => None,
            });
        }
        let mut monomials: Vec<Vec<u16>> = Vec::new();
        let mut index: HashMap<Vec<u16>, u32> = HashMap::new();
        let mut compile_poly = |polynomial: &CoefficientPolynomial| -> CompiledPoly {
            let mut terms: Vec<(Zp, u32)> = Vec::new();
            for term in polynomial {
                let mut value: Zp = term.coefficient.to_finite_field(&field);
                for (variable, &exponent) in term.exponents.iter().enumerate() {
                    if exponent == 0 {
                        continue;
                    }
                    if let Some(Some(fixed)) = fixed_values.get(variable) {
                        value = field.mul(&value, &field.pow(fixed, u64::from(exponent)));
                    }
                }
                if field.is_zero(&value) {
                    continue;
                }
                let key: Vec<u16> = free
                    .iter()
                    .map(|&variable| term.exponents.get(variable).copied().unwrap_or(0))
                    .collect();
                let next = index.len() as u32;
                let id = *index.entry(key.clone()).or_insert_with(|| {
                    monomials.push(key);
                    next
                });
                match terms.iter_mut().find(|(_, m)| *m == id) {
                    Some((c, _)) => field.add_assign(c, &value),
                    None => terms.push((value, id)),
                }
            }
            terms.retain(|(c, _)| !field.is_zero(c));
            CompiledPoly { terms }
        };
        let mut compile_entry = |coefficient: &Coefficient| -> Option<CompiledEntry> {
            let numerator = compile_poly(&coefficient.numerator);
            let denominator = compile_poly(&coefficient.denominator);
            if denominator.terms.is_empty() {
                return None;
            }
            Some(CompiledEntry {
                numerator,
                denominator: Some(denominator),
            })
        };
        let mut rows = Vec::with_capacity(self.system.rows.len());
        for row in &self.system.rows {
            let mut compiled = Vec::with_capacity(row.len());
            for (column, coefficient) in row {
                compiled.push((*column, compile_entry(coefficient)?));
            }
            rows.push(compiled);
        }
        let mut targets = Vec::with_capacity(self.routes.len());
        for route in &self.routes {
            let mut compiled = Vec::with_capacity(route.len());
            for (column, coefficient) in route {
                compiled.push((*column, compile_entry(coefficient)?));
            }
            targets.push(compiled);
        }
        // Fold constant denominators into the numerators.
        let constant: Option<u32> = index.get(&vec![0u16; free.len()]).copied();
        for entry in rows
            .iter_mut()
            .flatten()
            .chain(targets.iter_mut().flatten())
            .map(|(_, entry)| entry)
        {
            let Some(denominator) = &entry.denominator else {
                continue;
            };
            if denominator.terms.len() == 1 && Some(denominator.terms[0].1) == constant {
                let inverse = field.try_inv(&denominator.terms[0].0)?;
                for (c, _) in entry.numerator.terms.iter_mut() {
                    field.mul_assign(c, &inverse);
                }
                entry.denominator = None;
            }
        }
        let mut max_exponent = vec![0u16; free.len()];
        for monomial in &monomials {
            for (slot, &exponent) in monomial.iter().enumerate() {
                max_exponent[slot] = max_exponent[slot].max(exponent);
            }
        }
        Some(Compiled {
            field,
            monomials,
            max_exponent,
            rows,
            targets,
        })
    }
}

/// One coefficient compiled at a prime: `sum c * monomial(free values)`.
#[derive(Clone, Debug, Default)]
struct CompiledPoly {
    terms: Vec<(Zp, u32)>,
}

#[derive(Clone, Debug)]
struct CompiledEntry {
    numerator: CompiledPoly,
    /// `None` when the denominator is a nonzero constant (folded in).
    denominator: Option<CompiledPoly>,
}

/// The system and the target routes compiled at one prime.
pub(crate) struct Compiled {
    field: Zp64,
    /// Exponents of the free parameters of every distinct monomial.
    monomials: Vec<Vec<u16>>,
    max_exponent: Vec<u16>,
    rows: Vec<Vec<(u32, CompiledEntry)>>,
    targets: Vec<Vec<(u32, CompiledEntry)>>,
}

/// Outcome of one bunch: lane status and `targets x masters` values.
struct Bunch<const K: usize> {
    failures: [Option<LaneFailure>; K],
    /// Row-major `target * masters + master`; empty if every lane failed.
    values: Vec<[Zp; K]>,
}

fn lanes_zero<const K: usize, F: KernelField>(field: &F, values: &[F::E; K]) -> bool {
    values.iter().all(|value| field.is_zero(value))
}

const NONE: u32 = u32::MAX;

impl Compiled {
    pub(crate) fn field(&self) -> &Zp64 {
        &self.field
    }

    /// Monomial values per lane at the given free-parameter points.
    fn monomial_values<const K: usize>(&self, points: &[Vec<Zp>; K]) -> Vec<[Zp; K]> {
        let field = &self.field;
        let mut powers: Vec<Vec<[Zp; K]>> = Vec::with_capacity(self.max_exponent.len());
        for (slot, &top) in self.max_exponent.iter().enumerate() {
            let mut table = vec![[field.one(); K]];
            for e in 1..=usize::from(top) {
                let previous = table[e - 1];
                table.push(std::array::from_fn(|lane| {
                    field.mul(&previous[lane], &points[lane][slot])
                }));
            }
            powers.push(table);
        }
        self.monomials
            .iter()
            .map(|monomial| {
                let mut value = [field.one(); K];
                for (slot, &exponent) in monomial.iter().enumerate() {
                    if exponent > 0 {
                        let factor = &powers[slot][usize::from(exponent)];
                        for lane in 0..K {
                            value[lane] = field.mul(&value[lane], &factor[lane]);
                        }
                    }
                }
                value
            })
            .collect()
    }

    fn evaluate<const K: usize>(
        &self,
        entry: &CompiledEntry,
        monomials: &[[Zp; K]],
        failures: &mut [Option<LaneFailure>; K],
    ) -> [Zp; K] {
        let field = &self.field;
        let mut value = [field.zero(); K];
        for (c, m) in &entry.numerator.terms {
            let monomial = &monomials[*m as usize];
            for lane in 0..K {
                field.add_mul_assign(&mut value[lane], c, &monomial[lane]);
            }
        }
        if let Some(denominator) = &entry.denominator {
            let mut d = [field.zero(); K];
            for (c, m) in &denominator.terms {
                let monomial = &monomials[*m as usize];
                for lane in 0..K {
                    field.add_mul_assign(&mut d[lane], c, &monomial[lane]);
                }
            }
            for lane in 0..K {
                match field.try_inv(&d[lane]) {
                    Some(inverse) => value[lane] = field.mul(&value[lane], &inverse),
                    None => {
                        failures[lane].get_or_insert(LaneFailure::Pole);
                    }
                }
            }
        }
        value
    }

    /// One bunch of `K` points of the free parameters.
    fn probe<const K: usize, const N: usize>(
        &self,
        system: &ExactSystem<N>,
        points: &[Vec<Zp>; K],
    ) -> Bunch<K> {
        let monomials = self.monomial_values(points);
        let shape = KernelShape {
            ncols: system.columns.len(),
            pivots: &system.pivots,
            masters: &system.masters,
            full: system.full,
        };
        let (failures, values) = kernel::<K, Mont<'_>, CompiledEntry>(
            &Mont(&self.field),
            &shape,
            &self.rows,
            &self.targets,
            |entry, failures| self.evaluate(entry, &monomials, failures),
        );
        Bunch { failures, values }
    }

    /// Probe any number of points of one free parameter (`free = 1`) or of
    /// none (`free = 0`), in bunches of `K`; the last bunch is padded with
    /// its first point. Returns `targets x masters` values per point.
    pub(crate) fn probe_points<const K: usize, const N: usize>(
        &self,
        system: &ExactSystem<N>,
        xs: &[Zp],
        free: usize,
    ) -> Vec<Result<Vec<Zp>, LaneFailure>> {
        debug_assert!(
            free <= 1,
            "the bunch kernel probes at most one free parameter"
        );
        let entries = system.masters.len() * self.targets.len();
        let mut out = Vec::with_capacity(xs.len());
        for chunk in xs.chunks(K) {
            let points: [Vec<Zp>; K] = std::array::from_fn(|lane| {
                let x = chunk.get(lane).copied().unwrap_or(chunk[0]);
                vec![x; free]
            });
            let bunch = self.probe::<K, N>(system, &points);
            for lane in 0..chunk.len() {
                out.push(match bunch.failures[lane] {
                    Some(failure) => Err(failure),
                    None => Ok((0..entries)
                        .map(|entry| bunch.values[entry][lane])
                        .collect()),
                });
            }
        }
        out
    }
}

/// solve-rank: the field operations of the bunch kernel. [`Mont`] (Montgomery
/// form, any prime) and [`M61`] (the prime `2^61 - 1` in standard form, a
/// Mersenne reduction instead of Montgomery's) give identical values.
pub(crate) trait KernelField {
    type E: Copy;
    fn zero(&self) -> Self::E;
    fn one(&self) -> Self::E;
    fn is_zero(&self, a: &Self::E) -> bool;
    fn add_assign(&self, a: &mut Self::E, b: &Self::E);
    fn sub_assign(&self, a: &mut Self::E, b: &Self::E);
    fn mul(&self, a: &Self::E, b: &Self::E) -> Self::E;
    fn try_inv(&self, a: &Self::E) -> Option<Self::E>;
    #[inline(always)]
    fn sub_mul_assign(&self, a: &mut Self::E, b: &Self::E, c: &Self::E) {
        let product = self.mul(b, c);
        self.sub_assign(a, &product);
    }
    #[inline(always)]
    fn add_mul_assign(&self, a: &mut Self::E, b: &Self::E, c: &Self::E) {
        let product = self.mul(b, c);
        self.add_assign(a, &product);
    }
}

/// solve-rank: [`Zp64`] seen through [`KernelField`] (a wrapper, so that the
/// field's own `Ring` / `RingOps` methods stay unambiguous elsewhere).
#[derive(Clone, Copy)]
pub(crate) struct Mont<'a>(pub &'a Zp64);

impl KernelField for Mont<'_> {
    type E = Zp;
    #[inline(always)]
    fn zero(&self) -> Zp {
        Ring::zero(self.0)
    }
    #[inline(always)]
    fn one(&self) -> Zp {
        Ring::one(self.0)
    }
    #[inline(always)]
    fn is_zero(&self, a: &Zp) -> bool {
        Ring::is_zero(self.0, a)
    }
    #[inline(always)]
    fn add_assign(&self, a: &mut Zp, b: &Zp) {
        RingOps::add_assign(self.0, a, b)
    }
    #[inline(always)]
    fn sub_assign(&self, a: &mut Zp, b: &Zp) {
        RingOps::sub_assign(self.0, a, b)
    }
    #[inline(always)]
    fn mul(&self, a: &Zp, b: &Zp) -> Zp {
        RingOps::mul(self.0, a, b)
    }
    #[inline(always)]
    fn sub_mul_assign(&self, a: &mut Zp, b: &Zp, c: &Zp) {
        RingOps::sub_mul_assign(self.0, a, b, c)
    }
    #[inline(always)]
    fn add_mul_assign(&self, a: &mut Zp, b: &Zp, c: &Zp) {
        RingOps::add_mul_assign(self.0, a, b, c)
    }
    fn try_inv(&self, a: &Zp) -> Option<Zp> {
        Ring::try_inv(self.0, a)
    }
}

/// solve-rank: arithmetic modulo the Mersenne prime `2^61 - 1` on standard
/// representatives in `[0, p)`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct M61;

impl M61 {
    pub(crate) const P: u64 = (1u64 << 61) - 1;
}

impl KernelField for M61 {
    type E = u64;
    #[inline(always)]
    fn zero(&self) -> u64 {
        0
    }
    #[inline(always)]
    fn one(&self) -> u64 {
        1
    }
    #[inline(always)]
    fn is_zero(&self, a: &u64) -> bool {
        *a == 0
    }
    #[inline(always)]
    fn add_assign(&self, a: &mut u64, b: &u64) {
        let sum = *a + *b;
        *a = if sum >= Self::P { sum - Self::P } else { sum };
    }
    #[inline(always)]
    fn sub_assign(&self, a: &mut u64, b: &u64) {
        *a = if *a >= *b { *a - *b } else { *a + Self::P - *b };
    }
    #[inline(always)]
    fn mul(&self, a: &u64, b: &u64) -> u64 {
        // a, b < p: the product is below 2^122; its low 61 bits plus the
        // rest is below 2p - 1, so one conditional subtraction is canonical.
        let product = u128::from(*a) * u128::from(*b);
        let folded = (product as u64 & Self::P) + (product >> 61) as u64;
        if folded >= Self::P {
            folded - Self::P
        } else {
            folded
        }
    }
    fn try_inv(&self, a: &u64) -> Option<u64> {
        if *a == 0 {
            return None;
        }
        // Fermat: a^(p - 2).
        let (mut base, mut exponent, mut result) = (*a, Self::P - 2, 1u64);
        while exponent > 0 {
            if exponent & 1 == 1 {
                result = self.mul(&result, &base);
            }
            base = self.mul(&base, &base);
            exponent >>= 1;
        }
        Some(result)
    }
}

/// solve-rank (diagnostic): U tail entries substituted since the last
/// kernel-ab line.
static SUBSTITUTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// solve-rank (diagnostic): whether [`SUBSTITUTED`] counts (only inside a
/// kernel-ab measurement, so parallel lanes never share a written line).
static COUNTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// solve-rank: `accumulator[c] -= value * u` for every tail entry `(c, u)` of
/// a U row, queueing each `c`, with an optional prefetch of the accumulator
/// entry 12 tail positions ahead. (Measured on K3f: the loop is not
/// memory-bound, IPC ~2.1; neither the prefetch, the bitset queue nor the
/// Mersenne field moved its time: the work is the number of substituted
/// entries, ~2e11 per sample.)
#[inline(always)]
fn substitute<const K: usize, F: KernelField, Q: PendingColumns, const PREFETCH: bool>(
    field: &F,
    accumulator: &mut [[F::E; K]],
    queue: &mut Q,
    columns: &[u32],
    values: &[[F::E; K]],
    value: &[F::E; K],
) {
    const AHEAD: usize = 12;
    if COUNTING.load(std::sync::atomic::Ordering::Relaxed) {
        SUBSTITUTED.fetch_add(columns.len() as u64, std::sync::atomic::Ordering::Relaxed);
    }
    for (position, (&next, u)) in columns.iter().zip(values).enumerate() {
        #[cfg(target_arch = "x86_64")]
        if PREFETCH && let Some(&later) = columns.get(position + AHEAD) {
            // SAFETY: a prefetch is a hint and never faults; the address is
            // inside the accumulator (every tail column is below ncols).
            unsafe {
                use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                _mm_prefetch::<_MM_HINT_T0>(accumulator.as_ptr().add(later as usize).cast::<i8>());
            }
        }
        let slot = &mut accumulator[next as usize];
        for lane in 0..K {
            field.sub_mul_assign(&mut slot[lane], &value[lane], &u[lane]);
        }
        queue.insert(next);
    }
}

/// solve-rank: the pending columns of the row being reduced, popped in
/// ascending order. [`ColumnQueue`] (bitset tree, the default) and
/// [`HeapQueue`] (the binary heap it replaced, kept for measurements) pop
/// the same sequence.
pub(crate) trait PendingColumns {
    fn with_columns(n: usize) -> Self;
    fn insert(&mut self, column: u32);
    fn pop_min(&mut self) -> Option<u32>;
}

impl PendingColumns for ColumnQueue {
    fn with_columns(n: usize) -> Self {
        ColumnQueue::new(n)
    }
    #[inline(always)]
    fn insert(&mut self, column: u32) {
        ColumnQueue::insert(self, column)
    }
    #[inline(always)]
    fn pop_min(&mut self) -> Option<u32> {
        ColumnQueue::pop_min(self)
    }
}

/// The binary heap + membership flags of the kernel before solve-rank.
pub(crate) struct HeapQueue {
    heap: std::collections::BinaryHeap<std::cmp::Reverse<u32>>,
    queued: Vec<bool>,
}

impl PendingColumns for HeapQueue {
    fn with_columns(n: usize) -> Self {
        Self {
            heap: std::collections::BinaryHeap::new(),
            queued: vec![false; n],
        }
    }
    #[inline(always)]
    fn insert(&mut self, column: u32) {
        if !self.queued[column as usize] {
            self.queued[column as usize] = true;
            self.heap.push(std::cmp::Reverse(column));
        }
    }
    #[inline(always)]
    fn pop_min(&mut self) -> Option<u32> {
        let std::cmp::Reverse(column) = self.heap.pop()?;
        self.queued[column as usize] = false;
        Some(column)
    }
}

/// solve-rank: a set of column indices below `n` with ascending extraction:
/// a 64-ary tree of bitsets (level 0 holds one bit per column, a bit of
/// level `l + 1` says that the word below it is nonzero). Insert and
/// pop-min touch one word per level (four levels up to 16.7 M columns).
pub(crate) struct ColumnQueue {
    levels: Vec<Vec<u64>>,
}

impl ColumnQueue {
    pub(crate) fn new(n: usize) -> Self {
        let mut levels = Vec::new();
        let mut size = n.max(1);
        loop {
            let words = size.div_ceil(64);
            levels.push(vec![0u64; words]);
            if words == 1 {
                break;
            }
            size = words;
        }
        Self { levels }
    }

    /// Insert `column`; a column already present stays once.
    #[inline]
    pub(crate) fn insert(&mut self, column: u32) {
        let mut position = column as usize;
        for level in self.levels.iter_mut() {
            let word = &mut level[position >> 6];
            let was = *word;
            *word = was | (1u64 << (position & 63));
            if was != 0 {
                return;
            }
            position >>= 6;
        }
    }

    /// Remove and return the smallest column.
    #[inline]
    pub(crate) fn pop_min(&mut self) -> Option<u32> {
        let top = self.levels.len() - 1;
        if self.levels[top][0] == 0 {
            return None;
        }
        let mut position = 0usize;
        for level in self.levels.iter().rev() {
            let word = level[position];
            position = (position << 6) | word.trailing_zeros() as usize;
        }
        let column = position;
        for level in self.levels.iter_mut() {
            let word = &mut level[position >> 6];
            *word &= !(1u64 << (position & 63));
            if *word != 0 {
                break;
            }
            position >>= 6;
        }
        Some(column as u32)
    }
}

/// solve-t266: the shape of a kernel system: column count, the prescribed
/// pivot column of every row, the master columns (ascending) and the step.
pub(crate) struct KernelShape<'a> {
    pub ncols: usize,
    pub pivots: &'a [u32],
    pub masters: &'a [u32],
    pub full: bool,
}

/// The bunch kernel (forward elimination along the prescribed pivots, back
/// substitution restricted to the closure of the targets, `(target, master)`
/// values), generic in the row entry: `eval` gives an entry's values in the
/// `K` lanes. Returns the lane failures and the row-major `targets x masters`
/// values (empty when every lane lost a prescribed pivot).
/// solve-t266: factored out of [`Compiled::probe`] so that the explicit point
/// can run it on rows built modulo the prime at the point
/// ([`zp_kernel`]) instead of compiled exact rows.
fn kernel<const K: usize, F: KernelField, E>(
    field: &F,
    shape: &KernelShape<'_>,
    rows: &[Vec<(u32, E)>],
    targets: &[Vec<(u32, E)>],
    eval: impl FnMut(&E, &mut [Option<LaneFailure>; K]) -> [F::E; K],
) -> ([Option<LaneFailure>; K], Vec<[F::E; K]>) {
    kernel_with::<K, F, E, ColumnQueue, true>(field, shape, rows, targets, eval)
}

/// [`kernel`] with a chosen pending-column queue and prefetch (solve-rank:
/// measurements of the variants; all give the same values).
fn kernel_with<const K: usize, F: KernelField, E, Q: PendingColumns, const PREFETCH: bool>(
    field: &F,
    shape: &KernelShape<'_>,
    rows: &[Vec<(u32, E)>],
    targets: &[Vec<(u32, E)>],
    mut eval: impl FnMut(&E, &mut [Option<LaneFailure>; K]) -> [F::E; K],
) -> ([Option<LaneFailure>; K], Vec<[F::E; K]>) {
    let zero = [field.zero(); K];
    let ncols = shape.ncols;
    let mut failures: [Option<LaneFailure>; K] = [None; K];
    let mut accumulator = vec![zero; ncols];
    // solve-rank: the pending columns of the row being reduced. Columns are
    // popped in ascending order and a substitution only adds columns right
    // of the popped one (U tails), so a 64-ary bitset tree serves as the
    // priority queue (it replaced a binary heap: same pop order).
    let mut queue = Q::with_columns(ncols);
    let mut pivot_row = vec![NONE; ncols];
    // solve-elim: dead-column pruning. A column that is neither the
    // prescribed pivot of a selected row nor a master nor a target-route
    // column is never substituted and never read back: its entries cannot
    // reach a (target, master) value, so they are dropped at once instead
    // of being carried through every U row (the non-pivot "boundary"
    // integrals of a truncated box: ~800 per top-sector row at T266 L23).
    // The independent reference probe keeps every column.
    let mut live = vec![true; ncols];
    if std::env::var_os("RUSTRED_SB_KERNEL_KEEP_DEAD").is_none() {
        live.iter_mut().for_each(|flag| *flag = false);
        for &column in shape.pivots {
            live[column as usize] = true;
        }
        for &column in shape.masters {
            live[column as usize] = true;
        }
        for route in targets {
            for (column, _) in route {
                live[*column as usize] = true;
            }
        }
    }
    let mut u_ptr: Vec<usize> = vec![0];
    let mut u_col: Vec<u32> = Vec::new();
    let mut u_val: Vec<[F::E; K]> = Vec::new();
    // Forward elimination along the prescribed pivots.
    for (row, entries) in rows.iter().enumerate() {
        let expected = shape.pivots[row];
        for (column, entry) in entries {
            let c = *column as usize;
            if !live[c] {
                continue;
            }
            let value = eval(entry, &mut failures);
            let slot = &mut accumulator[c];
            for lane in 0..K {
                field.add_assign(&mut slot[lane], &value[lane]);
            }
            queue.insert(*column);
        }
        let mut found = false;
        if shape.full {
            // solve-elim: full-reduction step in acceptance order: every
            // column with a pivot is substituted; the first column
            // without one must be the prescribed pivot, later ones are
            // the tail of the new U row.
            let mut row_cols: Vec<u32> = Vec::new();
            let mut row_vals: Vec<[F::E; K]> = Vec::new();
            while let Some(column) = queue.pop_min() {
                let c = column as usize;
                let value = std::mem::replace(&mut accumulator[c], zero);
                if lanes_zero(field, &value) {
                    continue;
                }
                let pivot = pivot_row[c];
                if pivot != NONE {
                    let (start, end) = (u_ptr[pivot as usize], u_ptr[pivot as usize + 1]);
                    substitute::<K, F, Q, PREFETCH>(
                        field,
                        &mut accumulator,
                        &mut queue,
                        &u_col[start + 1..end],
                        &u_val[start + 1..end],
                        &value,
                    );
                } else if found {
                    row_cols.push(column);
                    row_vals.push(value);
                } else if column == expected {
                    found = true;
                    row_cols.push(column);
                    row_vals.push(value);
                } else {
                    for lane in 0..K {
                        if !field.is_zero(&value[lane]) {
                            failures[lane].get_or_insert(LaneFailure::Structure);
                        }
                    }
                }
            }
            if found {
                let mut inverse = [field.one(); K];
                for lane in 0..K {
                    match field.try_inv(&row_vals[0][lane]) {
                        Some(value) => inverse[lane] = value,
                        None => {
                            failures[lane].get_or_insert(LaneFailure::Pivot);
                        }
                    }
                }
                u_col.push(row_cols[0]);
                u_val.push([field.one(); K]);
                for (column, value) in row_cols.iter().zip(&row_vals).skip(1) {
                    u_col.push(*column);
                    u_val.push(std::array::from_fn(|lane| {
                        field.mul(&value[lane], &inverse[lane])
                    }));
                }
                u_ptr.push(u_col.len());
                pivot_row[expected as usize] = (u_ptr.len() - 2) as u32;
            }
        }
        while !shape.full
            && let Some(column) = queue.pop_min()
        {
            let c = column as usize;
            let value = std::mem::replace(&mut accumulator[c], zero);
            if lanes_zero(field, &value) {
                continue;
            }
            let pivot = pivot_row[c];
            if pivot != NONE {
                let (start, end) = (u_ptr[pivot as usize], u_ptr[pivot as usize + 1]);
                substitute::<K, F, Q, PREFETCH>(
                    field,
                    &mut accumulator,
                    &mut queue,
                    &u_col[start + 1..end],
                    &u_val[start + 1..end],
                    &value,
                );
            } else if column == expected {
                let mut inverse = [field.one(); K];
                for lane in 0..K {
                    match field.try_inv(&value[lane]) {
                        Some(value) => inverse[lane] = value,
                        None => {
                            failures[lane].get_or_insert(LaneFailure::Pivot);
                        }
                    }
                }
                u_col.push(column);
                u_val.push([field.one(); K]);
                while let Some(next) = queue.pop_min() {
                    let n = next as usize;
                    let value = std::mem::replace(&mut accumulator[n], zero);
                    if lanes_zero(field, &value) {
                        continue;
                    }
                    u_col.push(next);
                    u_val.push(std::array::from_fn(|lane| {
                        field.mul(&value[lane], &inverse[lane])
                    }));
                }
                u_ptr.push(u_col.len());
                pivot_row[c] = (u_ptr.len() - 2) as u32;
                found = true;
                break;
            } else {
                // Nonzero left of the prescribed pivot: these lanes
                // specialise to another pivot structure.
                for lane in 0..K {
                    if !field.is_zero(&value[lane]) {
                        failures[lane].get_or_insert(LaneFailure::Structure);
                    }
                }
            }
        }
        if !found {
            // The prescribed pivot vanished in every lane.
            for failure in failures.iter_mut() {
                failure.get_or_insert(LaneFailure::Pivot);
            }
            return (failures, Vec::new());
        }
    }
    // Back substitution restricted to the closure of the targets.
    let mut seen = vec![false; ncols];
    let mut stack: Vec<u32> = Vec::new();
    for route in targets {
        for (column, _) in route {
            if !seen[*column as usize] {
                seen[*column as usize] = true;
                stack.push(*column);
            }
        }
    }
    let mut closure_pivots: Vec<u32> = Vec::new();
    let mut candidates: Vec<u32> = Vec::new();
    while let Some(column) = stack.pop() {
        let pivot = pivot_row[column as usize];
        if pivot == NONE {
            candidates.push(column);
            continue;
        }
        closure_pivots.push(column);
        let (start, end) = (u_ptr[pivot as usize], u_ptr[pivot as usize + 1]);
        for &next in &u_col[start + 1..end] {
            if !seen[next as usize] {
                seen[next as usize] = true;
                stack.push(next);
            }
        }
    }
    candidates.sort_unstable();
    closure_pivots.sort_unstable();
    let mut candidate_slot = vec![NONE; ncols];
    for (slot, &column) in candidates.iter().enumerate() {
        candidate_slot[column as usize] = slot as u32;
    }
    let mut reduced_slot = vec![NONE; ncols];
    let mut reduced: Vec<Vec<(u32, [F::E; K])>> = Vec::with_capacity(closure_pivots.len());
    let mut dense = vec![zero; candidates.len()];
    let mut touched_flag = vec![false; candidates.len()];
    let mut touched: Vec<u32> = Vec::new();
    for &column in closure_pivots.iter().rev() {
        let pivot = pivot_row[column as usize] as usize;
        for position in u_ptr[pivot] + 1..u_ptr[pivot + 1] {
            let next = u_col[position] as usize;
            let u = &u_val[position];
            let slot = candidate_slot[next];
            if slot != NONE {
                let target = &mut dense[slot as usize];
                for lane in 0..K {
                    field.sub_assign(&mut target[lane], &u[lane]);
                }
                if !touched_flag[slot as usize] {
                    touched_flag[slot as usize] = true;
                    touched.push(slot);
                }
            } else {
                let tail = reduced_slot[next];
                debug_assert!(tail != NONE, "closure pivots are reduced easiest first");
                for (candidate, weight) in &reduced[tail as usize] {
                    let target = &mut dense[*candidate as usize];
                    for lane in 0..K {
                        field.sub_mul_assign(&mut target[lane], &u[lane], &weight[lane]);
                    }
                    if !touched_flag[*candidate as usize] {
                        touched_flag[*candidate as usize] = true;
                        touched.push(*candidate);
                    }
                }
            }
        }
        touched.sort_unstable();
        let mut row = Vec::with_capacity(touched.len());
        for &slot in &touched {
            touched_flag[slot as usize] = false;
            let value = std::mem::replace(&mut dense[slot as usize], zero);
            if !lanes_zero(field, &value) {
                row.push((slot, value));
            }
        }
        touched.clear();
        reduced_slot[column as usize] = reduced.len() as u32;
        reduced.push(row);
    }
    // Targets over the masters.
    let masters = shape.masters;
    let mut master_position = vec![NONE; candidates.len()];
    for (slot, column) in candidates.iter().enumerate() {
        if let Ok(position) = masters.binary_search(column) {
            master_position[slot] = position as u32;
        }
    }
    let mut values = vec![zero; targets.len() * masters.len()];
    let mut stray = [false; K];
    let one = [field.one(); K];
    for (target, route) in targets.iter().enumerate() {
        let base = target * masters.len();
        for (column, entry) in route {
            let factor = eval(entry, &mut failures);
            let c = *column as usize;
            let terms: Vec<(u32, &[F::E; K])> = if candidate_slot[c] != NONE {
                vec![(candidate_slot[c], &one)]
            } else {
                reduced[reduced_slot[c] as usize]
                    .iter()
                    .map(|(slot, weight)| (*slot, weight))
                    .collect()
            };
            for (slot, weight) in terms {
                let position = master_position[slot as usize];
                if position == NONE {
                    for lane in 0..K {
                        if !field.is_zero(&weight[lane]) && !field.is_zero(&factor[lane]) {
                            stray[lane] = true;
                        }
                    }
                    continue;
                }
                let out = &mut values[base + position as usize];
                for lane in 0..K {
                    field.add_mul_assign(&mut out[lane], &factor[lane], &weight[lane]);
                }
            }
        }
    }
    for lane in 0..K {
        if stray[lane] {
            failures[lane].get_or_insert(LaneFailure::Master);
        }
    }
    (failures, values)
}

/// solve-t266: the kernel at one point on rows whose entries are already
/// values modulo the prime (the explicit point's rows from the Zp row
/// factory at that point): `targets x masters` values, or the failure.
pub(crate) fn zp_kernel(
    field: &Zp64,
    shape: &KernelShape<'_>,
    rows: &[Vec<(u32, Zp)>],
    targets: &[Vec<(u32, Zp)>],
) -> Result<Vec<Zp>, LaneFailure> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let mersenne = field.get_prime() == M61::P;
    let default = if mersenne && std::env::var_os("RUSTRED_SB_KERNEL_MONTGOMERY").is_none() {
        KernelVariant::BitsM61
    } else {
        KernelVariant::BitsMont
    };
    // solve-rank (diagnostic): RUSTRED_SB_KERNEL_AB=<n> runs every variant on
    // the first n calls, prints its seconds, and refuses a disagreement.
    let ab = std::env::var("RUSTRED_SB_KERNEL_AB")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if CALLS.fetch_add(1, Ordering::Relaxed) < ab {
        let mut reference: Option<Result<Vec<Zp>, LaneFailure>> = None;
        COUNTING.store(true, Ordering::Relaxed);
        SUBSTITUTED.store(0, Ordering::Relaxed);
        for variant in KernelVariant::ALL {
            if !mersenne && variant.mersenne() {
                continue;
            }
            let started = std::time::Instant::now();
            let result = zp_kernel_variant(field, variant, shape, rows, targets);
            let seconds = started.elapsed().as_secs_f64();
            eprintln!(
                "[sector-box kernel-ab] {:<14} {:>9.2}s ({:.2}s per point) rows {} columns {} substituted {}",
                variant.label(),
                seconds,
                seconds / variant.lanes() as f64,
                rows.len(),
                shape.ncols,
                SUBSTITUTED.swap(0, Ordering::Relaxed)
            );
            match &reference {
                None => reference = Some(result),
                Some(first) => assert_eq!(first, &result, "kernel variants disagree"),
            }
        }
        COUNTING.store(false, Ordering::Relaxed);
    }
    zp_kernel_variant(field, default, shape, rows, targets)
}

/// solve-rank: the measured kernel variants (queue x field x prefetch).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KernelVariant {
    HeapMont,
    HeapM61,
    BitsMont,
    BitsM61,
    BitsM61NoPrefetch,
    /// K lanes carrying the same point: the traversal of a K-point bunch
    /// (the finite-field lane's shape, default K = 8), timed per point.
    Lanes4M61,
    Lanes8M61,
    Lanes8Mont,
}

impl KernelVariant {
    const ALL: [Self; 8] = [
        Self::HeapMont,
        Self::BitsM61,
        Self::Lanes8M61,
        Self::Lanes4M61,
        Self::Lanes8Mont,
        Self::HeapM61,
        Self::BitsMont,
        Self::BitsM61NoPrefetch,
    ];
    fn mersenne(self) -> bool {
        matches!(
            self,
            Self::HeapM61
                | Self::BitsM61
                | Self::BitsM61NoPrefetch
                | Self::Lanes4M61
                | Self::Lanes8M61
        )
    }
    fn lanes(self) -> usize {
        match self {
            Self::Lanes4M61 => 4,
            Self::Lanes8M61 | Self::Lanes8Mont => 8,
            _ => 1,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::HeapMont => "heap-mont",
            Self::HeapM61 => "heap-m61",
            Self::BitsMont => "bits-mont",
            Self::BitsM61 => "bits-m61",
            Self::BitsM61NoPrefetch => "bits-m61-nopf",
            Self::Lanes4M61 => "lanes4-m61",
            Self::Lanes8M61 => "lanes8-m61",
            Self::Lanes8Mont => "lanes8-mont",
        }
    }
}

fn zp_kernel_variant(
    field: &Zp64,
    variant: KernelVariant,
    shape: &KernelShape<'_>,
    rows: &[Vec<(u32, Zp)>],
    targets: &[Vec<(u32, Zp)>],
) -> Result<Vec<Zp>, LaneFailure> {
    fn finish<T>(
        (failures, values): ([Option<LaneFailure>; 1], Vec<[T; 1]>),
        mut back: impl FnMut(T) -> Zp,
    ) -> Result<Vec<Zp>, LaneFailure> {
        match failures[0] {
            Some(failure) => Err(failure),
            None => Ok(values.into_iter().map(|[value]| back(value)).collect()),
        }
    }
    let mont = Mont(field);
    let standard = |value: &Zp, _: &mut [Option<LaneFailure>; 1]| [field.from_element(value)];
    let back = |value: u64| field.to_element(value);
    match variant {
        KernelVariant::HeapMont => finish(
            kernel_with::<1, Mont<'_>, Zp, HeapQueue, false>(
                &mont,
                shape,
                rows,
                targets,
                |v, _| [*v],
            ),
            |v| v,
        ),
        KernelVariant::BitsMont => finish(
            kernel_with::<1, Mont<'_>, Zp, ColumnQueue, true>(
                &mont,
                shape,
                rows,
                targets,
                |v, _| [*v],
            ),
            |v| v,
        ),
        KernelVariant::HeapM61 => finish(
            kernel_with::<1, M61, Zp, HeapQueue, false>(&M61, shape, rows, targets, standard),
            back,
        ),
        KernelVariant::BitsM61 => finish(
            kernel_with::<1, M61, Zp, ColumnQueue, true>(&M61, shape, rows, targets, standard),
            back,
        ),
        KernelVariant::BitsM61NoPrefetch => finish(
            kernel_with::<1, M61, Zp, ColumnQueue, false>(&M61, shape, rows, targets, standard),
            back,
        ),
        KernelVariant::Lanes4M61 => finish_lanes(kernel_with::<4, M61, Zp, ColumnQueue, true>(
            &M61,
            shape,
            rows,
            targets,
            |v, _| [field.from_element(v); 4],
        ))
        .map(|values| values.into_iter().map(back).collect()),
        KernelVariant::Lanes8M61 => finish_lanes(kernel_with::<8, M61, Zp, ColumnQueue, true>(
            &M61,
            shape,
            rows,
            targets,
            |v, _| [field.from_element(v); 8],
        ))
        .map(|values| values.into_iter().map(back).collect()),
        KernelVariant::Lanes8Mont => {
            finish_lanes(kernel_with::<8, Mont<'_>, Zp, ColumnQueue, true>(
                &mont,
                shape,
                rows,
                targets,
                |v, _| [*v; 8],
            ))
        }
    }
}

/// solve-rank: lane 0 of a bunch whose lanes carry the same point; every
/// lane must agree with lane 0 (a check of the lane arithmetic).
fn finish_lanes<T: Copy + PartialEq + std::fmt::Debug, const K: usize>(
    (failures, values): ([Option<LaneFailure>; K], Vec<[T; K]>),
) -> Result<Vec<T>, LaneFailure> {
    if let Some(failure) = failures[0] {
        return Err(failure);
    }
    assert!(
        failures.iter().all(Option::is_none),
        "identical lanes failed differently"
    );
    Ok(values
        .into_iter()
        .map(|lanes| {
            assert!(
                lanes.iter().all(|value| *value == lanes[0]),
                "identical lanes disagree"
            );
            lanes[0]
        })
        .collect())
}

/// solve-t266: the `targets x masters` values of rows given by integral,
/// modulo the prime (rows of the Zp row factory at a point), eliminated by
/// the bunch kernel along the prescribed pivot of every row. Columns are
/// every integral of the rows, pivots, masters and routes, hardest first;
/// `masters` are returned in that column order. Runs on the current Rayon
/// pool. Returns the values, the ordered masters and `(columns, terms)`.
#[allow(clippy::type_complexity)]
pub(crate) fn zp_rows_values<const N: usize>(
    order: &super::order::BoxOrder<N>,
    full: bool,
    field: &Zp64,
    rows: &[Vec<Term<N, Zp>>],
    pivots: &[Integral<N>],
    masters: &[Integral<N>],
    routes: &[Vec<(Integral<N>, Zp)>],
) -> Result<(Vec<Zp>, Vec<Integral<N>>, (usize, usize)), LaneFailure> {
    use rayon::prelude::*;
    let mut columns: Vec<Integral<N>> = rows
        .par_iter()
        .flat_map_iter(|row| row.iter().map(|term| term.integral))
        .collect();
    columns.extend_from_slice(pivots);
    columns.extend_from_slice(masters);
    for route in routes {
        columns.extend(route.iter().map(|(integral, _)| *integral));
    }
    columns.par_sort_unstable_by(|left, right| order.compare(left, right));
    columns.dedup_by(|a, b| order.compare(a, b) == std::cmp::Ordering::Equal);
    // A hash index: a binary search with the order's comparator per term was
    // 27 s of 65 s on 30 M terms.
    let lookup: HashMap<Integral<N>, u32> = columns
        .iter()
        .enumerate()
        .map(|(column, integral)| (*integral, column as u32))
        .collect();
    let index = |integral: &Integral<N>| -> u32 { lookup[integral] };
    let kernel_rows: Vec<Vec<(u32, Zp)>> = rows
        .par_iter()
        .map(|row| {
            row.iter()
                .map(|term| (index(&term.integral), term.coefficient))
                .collect()
        })
        .collect();
    let terms = kernel_rows.iter().map(Vec::len).sum();
    let kernel_routes: Vec<Vec<(u32, Zp)>> = routes
        .iter()
        .map(|route| {
            route
                .iter()
                .map(|(integral, value)| (index(integral), *value))
                .collect()
        })
        .collect();
    let pivot_columns: Vec<u32> = pivots.iter().map(index).collect();
    let mut master_columns: Vec<u32> = masters.iter().map(index).collect();
    master_columns.sort_unstable();
    master_columns.dedup();
    let shape = KernelShape {
        ncols: columns.len(),
        pivots: &pivot_columns,
        masters: &master_columns,
        full,
    };
    let values = zp_kernel(field, &shape, &kernel_rows, &kernel_routes)?;
    let ordered = master_columns
        .iter()
        .map(|&column| columns[column as usize])
        .collect();
    Ok((values, ordered, (columns.len(), terms)))
}

/// The independent reference probe at one point (all parameters given):
/// Symbolica's sparse row reducer with pivot search, the session's replay
/// guard and the modular-pass back substitution. Returns `targets x
/// masters` values, or the failure.
pub(crate) fn reference_probe<const N: usize>(
    request: &LaneRequest<N>,
    field: &Zp64,
    point: &[Zp],
) -> Result<Vec<Zp>, LaneFailure> {
    let system = &request.system;
    let evaluate = |coefficient: &Coefficient| -> Result<Zp, LaneFailure> {
        let map = |value: &Integer| value.to_finite_field(field);
        let numerator = coefficient.numerator.evaluate_with_coeff_map(
            map,
            &point[..coefficient.numerator.nvars()],
            field,
        );
        let denominator = coefficient.denominator.evaluate_with_coeff_map(
            map,
            &point[..coefficient.denominator.nvars()],
            field,
        );
        let inverse = field.try_inv(&denominator).ok_or(LaneFailure::Pole)?;
        Ok(field.mul(&numerator, &inverse))
    };
    let mut rows: Vec<Vec<Term<N, Zp>>> = Vec::with_capacity(system.rows.len());
    for row in &system.rows {
        let mut terms = Vec::with_capacity(row.len());
        for (column, coefficient) in row {
            let value = evaluate(coefficient)?;
            if !field.is_zero(&value) {
                terms.push(Term {
                    integral: system.columns[*column as usize],
                    coefficient: value,
                });
            }
        }
        rows.push(terms);
    }
    let expected: Vec<Integral<N>> = system
        .pivots
        .iter()
        .map(|&column| system.columns[column as usize])
        .collect();
    let masters: Vec<Integral<N>> = system
        .masters
        .iter()
        .map(|&column| system.columns[column as usize])
        .collect();
    let mut routes: Vec<Vec<(Integral<N>, Zp)>> = Vec::with_capacity(request.routes.len());
    for route in &request.routes {
        let mut terms = Vec::with_capacity(route.len());
        for (column, coefficient) in route {
            terms.push((system.columns[*column as usize], evaluate(coefficient)?));
        }
        routes.push(terms);
    }
    reference_values(
        &system.order,
        system.full,
        field,
        &rows,
        &expected,
        &masters,
        &routes,
    )
}

/// solve-t266: the reference elimination on rows given as values modulo the
/// prime (Symbolica's sparse row reducer WITH pivot search; the replay guard
/// only compares the pivot it finds): `routes` are the targets' images on
/// system integrals, `masters` in column order. Returns `targets x masters`
/// values, or the failure.
pub(crate) fn reference_values<const N: usize>(
    order: &Arc<super::order::BoxOrder<N>>,
    full: bool,
    field: &Zp64,
    rows: &[Vec<Term<N, Zp>>],
    expected: &[Integral<N>],
    masters: &[Integral<N>],
    routes: &[Vec<(Integral<N>, Zp)>],
) -> Result<Vec<Zp>, LaneFailure> {
    // An independent elimination WITH pivot search (Symbolica's reducer; the
    // replay guard only compares the pivot it finds): the lead-only step for
    // a pivot-ordered selection, the full step for an acceptance-ordered one
    // (solve-elim: the lead-only step over a long full-session selection costs
    // what the profile measured for lead-only).
    let replay = if full {
        Replay::new_full(order.clone(), field.clone(), rows, expected)
    } else {
        Replay::new(order.clone(), field.clone(), rows, expected)
    }
    .map_err(|_| LaneFailure::Pivot)?;
    let mut demand = Vec::new();
    for route in routes {
        for (integral, _) in route {
            if let Some(index) = replay.column_index(integral) {
                demand.push(index);
            }
        }
    }
    demand.sort_unstable();
    demand.dedup();
    let reached = closure(&replay, &demand);
    let reduced = reduced_rows(&replay, &reached, &demand);
    let mut by_column: HashMap<Integral<N>, &Vec<(usize, Zp)>> = HashMap::new();
    for (index, &column) in demand.iter().enumerate() {
        by_column.insert(replay.column(column), &reduced[index]);
    }
    let mut values = vec![field.zero(); routes.len() * masters.len()];
    for (target, route) in routes.iter().enumerate() {
        for (integral, factor) in route {
            let terms: Vec<(Integral<N>, Zp)> = match by_column.get(integral) {
                Some(row) => row
                    .iter()
                    .map(|(candidate, weight)| (replay.column(*candidate), *weight))
                    .collect(),
                // In no selected row: a master by itself.
                None => vec![(*integral, field.one())],
            };
            for (integral, weight) in terms {
                if field.is_zero(&weight) || field.is_zero(factor) {
                    continue;
                }
                let position = masters
                    .binary_search_by(|master| order.compare(master, &integral))
                    .map_err(|_| LaneFailure::Master)?;
                let out = &mut values[target * masters.len() + position];
                field.add_mul_assign(out, factor, &weight);
            }
        }
    }
    Ok(values)
}

/// The `(target, master)` values at one explicit point
/// (every parameter fixed) modulo `prime`, from the bunch kernel and
/// cross-checked with the reference probe. Canonical residues.
pub(crate) fn probe_explicit<const N: usize>(
    request: &LaneRequest<N>,
    prime: u64,
) -> Result<Vec<u64>, SolverError> {
    if !request.free().is_empty() {
        return Err(SolverError::InvalidInput(
            "an explicit sample fixes every parameter".into(),
        ));
    }
    if !(3..1 << 63).contains(&prime) || !Integer::from(prime).is_prime(0) {
        return Err(SolverError::InvalidInput(format!(
            "explicit sample prime {prime} is not an odd prime below 2^63"
        )));
    }
    let unlucky = |failure: LaneFailure| SolverError::UnluckyBoxSample {
        phase: match failure {
            LaneFailure::Pole => BoxPhase::Conditions,
            LaneFailure::Master => BoxPhase::MasterTest,
            _ => BoxPhase::Replay,
        },
    };
    let clock = std::time::Instant::now();
    let compiled = request
        .compile(prime)
        .ok_or(SolverError::UnluckyBoxSample {
            phase: BoxPhase::Conditions,
        })?;
    let compile_seconds = clock.elapsed().as_secs_f64();
    let field = compiled.field().clone();
    let clock = std::time::Instant::now();
    let kernel = compiled
        .probe_points::<1, N>(&request.system, &[field.zero()], 0)
        .pop()
        .expect("one point")
        .map_err(unlucky)?;
    let kernel_seconds = clock.elapsed().as_secs_f64();
    let clock = std::time::Instant::now();
    let point: Vec<Zp> = request
        .fixed
        .iter()
        .map(|value| rational_image(value.as_ref().expect("all fixed"), &field))
        .collect::<Option<_>>()
        .ok_or(SolverError::UnluckyBoxSample {
            phase: BoxPhase::Conditions,
        })?;
    let reference = reference_probe(request, &field, &point).map_err(unlucky)?;
    if std::env::var_os("RUSTRED_SB_PROGRESS").is_some() {
        eprintln!(
            "[sector-box] explicit sample at prime {prime}: compile {compile_seconds:.2}s, kernel (one point) {kernel_seconds:.2}s, reference elimination {:.2}s",
            clock.elapsed().as_secs_f64()
        );
    }
    if kernel != reference {
        return Err(SolverError::Certification(format!(
            "explicit sample at prime {prime}: bunch kernel and reference probe disagree"
        )));
    }
    Ok(kernel
        .iter()
        .map(|value| field.from_element(value))
        .collect())
}

#[cfg(test)]
mod queue_tests {
    use super::ColumnQueue;
    use std::collections::BTreeSet;

    /// The bitset queue pops exactly what an ordered set pops, for arbitrary
    /// inserts, duplicates, and the kernel's pattern (pop, then insert
    /// columns right of the popped one), at sizes around the level edges.
    #[test]
    fn column_queue_pops_like_an_ordered_set() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for &n in &[1usize, 63, 64, 65, 4095, 4096, 4097, 262_145, 300_000] {
            let mut queue = ColumnQueue::new(n);
            let mut reference = BTreeSet::new();
            for _round in 0..20 {
                for _ in 0..50 {
                    let column = (next() % n as u64) as u32;
                    queue.insert(column);
                    reference.insert(column);
                }
                // kernel pattern: pop the smallest, insert larger ones
                for _ in 0..30 {
                    let expected = reference.pop_first();
                    assert_eq!(queue.pop_min(), expected);
                    let Some(popped) = expected else { break };
                    for _ in 0..3 {
                        let span = n as u64 - u64::from(popped);
                        if span > 1 {
                            let column = popped + 1 + (next() % (span - 1)) as u32;
                            queue.insert(column);
                            reference.insert(column);
                        }
                    }
                }
            }
            while let Some(expected) = reference.pop_first() {
                assert_eq!(queue.pop_min(), Some(expected));
            }
            assert_eq!(queue.pop_min(), None);
        }
    }
}

#[cfg(test)]
mod m61_tests {
    use super::{KernelField, KernelShape, M61, Mont, kernel};
    use symbolica::domains::RingOps;
    use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// M61 arithmetic on standard representatives equals Zp64's Montgomery
    /// arithmetic at the prime 2^61 - 1 (edges included).
    #[test]
    fn m61_equals_montgomery() {
        let field = Zp64::new(M61::P);
        let mut state = 0x1234_5678_9abc_def1u64;
        let mut samples: Vec<u64> = vec![0, 1, 2, M61::P - 1, M61::P - 2, 1 << 60, (1 << 61) - 3];
        for _ in 0..2000 {
            samples.push(xorshift(&mut state) % M61::P);
        }
        for (i, &a) in samples.iter().enumerate() {
            let b = samples[(i * 7 + 3) % samples.len()];
            let (ma, mb) = (field.to_element(a), field.to_element(b));
            assert_eq!(M61.mul(&a, &b), field.from_element(&field.mul(&ma, &mb)));
            let mut x = a;
            M61.add_assign(&mut x, &b);
            assert_eq!(x, field.from_element(&field.add(&ma, &mb)));
            let mut y = a;
            M61.sub_assign(&mut y, &b);
            assert_eq!(y, field.from_element(&field.sub(&ma, &mb)));
            if a != 0 {
                let inverse = M61.try_inv(&a).unwrap();
                assert_eq!(M61.mul(&a, &inverse), 1);
            }
        }
        assert_eq!(M61.try_inv(&0), None);
    }

    /// The kernel gives the same values with the Mersenne field as with the
    /// Montgomery field, full and lead steps, on random systems with
    /// prescribed pivots (row i pivots column i; entries left of it are
    /// earlier pivots, entries right of it random; the last columns are the
    /// masters).
    #[test]
    fn kernel_m61_equals_kernel_montgomery() {
        let field = Zp64::new(M61::P);
        let mut state = 0x0fed_cba9_8765_4321u64;
        for full in [true, false] {
            let (n, m) = (300usize, 20usize);
            let ncols = n + m;
            let mut rows: Vec<Vec<(u32, u64)>> = Vec::new();
            for i in 0..n {
                let mut columns = std::collections::BTreeSet::new();
                columns.insert(i as u32);
                for _ in 0..6 {
                    if i > 0 {
                        columns.insert((xorshift(&mut state) % i as u64) as u32);
                    }
                    let right = i as u64 + 1 + xorshift(&mut state) % (ncols - i - 1) as u64;
                    columns.insert(right as u32);
                }
                rows.push(
                    columns
                        .into_iter()
                        .map(|c| (c, 1 + xorshift(&mut state) % (M61::P - 1)))
                        .collect(),
                );
            }
            let targets: Vec<Vec<(u32, u64)>> = (0..5)
                .map(|t| vec![(t as u32 * 7, 1 + t as u64), (t as u32 * 11 + 3, 5)])
                .collect();
            let pivots: Vec<u32> = (0..n as u32).collect();
            let masters: Vec<u32> = (n as u32..ncols as u32).collect();
            let shape = KernelShape {
                ncols,
                pivots: &pivots,
                masters: &masters,
                full,
            };
            let to_mont = |rows: &[Vec<(u32, u64)>]| -> Vec<Vec<(u32, super::Zp)>> {
                rows.iter()
                    .map(|row| row.iter().map(|&(c, v)| (c, field.to_element(v))).collect())
                    .collect()
            };
            let (mont_rows, mont_targets) = (to_mont(&rows), to_mont(&targets));
            let (fail_m, values_m) = kernel::<1, Mont<'_>, super::Zp>(
                &Mont(&field),
                &shape,
                &mont_rows,
                &mont_targets,
                |v, _| [*v],
            );
            let (fail_s, values_s) =
                kernel::<1, M61, u64>(&M61, &shape, &rows, &targets, |v, _| [*v]);
            assert_eq!(fail_m, fail_s);
            assert!(
                fail_m[0].is_none(),
                "random system lost a pivot: {fail_m:?}"
            );
            assert_eq!(values_m.len(), values_s.len());
            assert!(values_s.iter().any(|[v]| *v != 0));
            for ([a], [b]) in values_m.iter().zip(&values_s) {
                assert_eq!(field.from_element(a), *b);
            }
        }
    }
}
