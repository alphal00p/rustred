//! Modular-sampled reconstruction of ONE target row of a fixed elimination trace (p5l-lift-sampled, hypothesis H2).
//!
//! The caller supplies an oracle: active-variable point mod p -> values of the (fixed, ordered) support columns of the
//! normalized target row, or None for an unusable point (pole of a source coefficient, non-generic pivot trace, extra
//! column). Steps:
//! 1. degree probe: Thiele interpolation along one line per variable and one generic line (3 fresh confirmations per
//!    column) gives per column total and per-variable (numerator, denominator) degrees, and the same for F = sum r_i c_i
//!    with random r_i, whose reduced denominator is the common denominator L of the row (generic r);
//! 2. per prime: a dense ansatz F*L - N_F = 0 with the exact degree boxes gives L (1-dim kernel, fixed normalization
//!    monomial; with one active variable on distinct nodes the kernel is read off the extended Euclidean remainder
//!    sequence of prod(x - x_i) and the interpolant of F in O(k^2), otherwise one `Matrix<Zp64>` row reduction); then every column P_i = c_i*L is a polynomial in one shared monomial box, solved against all columns
//!    at once (extra sample rows must be consistent). With one active variable (the p-integral case, d only) the box is
//!    1, x, ..., x^(u-1) and the sample matrix is a Vandermonde matrix: it is solved in Lagrange form on u distinct
//!    nodes (weights and master polynomial from Symbolica's `VandermondeMatrix`, u^2 multiply-adds per column) and
//!    every other sample row is checked; otherwise one row reduction of [V | Y] (`Matrix<Zp64>`);
//! 3. CRT over primes + maximal-quotient rational reconstruction, accepted when the next prime agrees.
//! Nothing here is authority: the caller verifies the result at fresh points of a fresh prime (and a mutation control).
//! Arithmetic is Symbolica's branch-free Montgomery `Zp64`; the oracle boundary, the prime images and the CRT keep
//! standard u64 residues, so every result is the same residue as before.

#![allow(
    clippy::too_many_arguments,
    clippy::type_complexity,
    clippy::needless_range_loop,
    clippy::explicit_counter_loop,
    clippy::collapsible_if,
    clippy::doc_lazy_continuation,
    reason = "self-contained numeric kernel (p5l-lift-sampled), kept close to its standalone trace_probe source"
)]

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use symbolica::domains::finite_field::{FiniteFieldCore, ToFiniteField, Zp64};
use symbolica::domains::integer::Integer;
use symbolica::domains::rational::Rational;
use symbolica::domains::{Field, Ring, RingOps, Set};
use symbolica::poly::PolyVariable;
use symbolica::poly::univariate::UnivariatePolynomial;
use symbolica::tensors::matrix::{Matrix, VandermondeMatrix};

/// A residue of the prime's `Zp64` (Montgomery form).
type E = <Zp64 as Set>::Element;

/// Deterministic xorshift generator (reproducible sample points per seed).
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn element(&mut self, p: u64) -> u64 {
        1 + self.next() % (p - 1)
    }
}

pub trait Oracle: Sync {
    /// Number of active variables.
    fn nvars(&self) -> usize;
    /// Number of support columns of the target row (fixed order).
    fn ncols(&self) -> usize;
    /// Support-column values at `point` mod `p`, or None for an unusable point.
    fn eval(&self, p: u64, point: &[u64]) -> Option<Vec<u64>>;
}

/// Evaluate the oracle at many points with `threads` worker threads.
pub fn eval_many<O: Oracle>(
    oracle: &O,
    p: u64,
    points: &[Vec<u64>],
    threads: usize,
) -> Vec<Option<Vec<u64>>> {
    let next = AtomicUsize::new(0);
    let out: Vec<std::sync::Mutex<Option<Vec<u64>>>> =
        points.iter().map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, AtomicOrdering::Relaxed);
                    if i >= points.len() {
                        break;
                    }
                    let value = oracle.eval(p, &points[i]);
                    *out[i].lock().unwrap() = value;
                }
            });
        }
    });
    out.into_iter().map(|m| m.into_inner().unwrap()).collect()
}

fn residues(f: &Zp64, values: &[u64]) -> Vec<E> {
    values.iter().map(|&c| f.to_element(c)).collect()
}

fn standard(f: &Zp64, values: &[E]) -> Vec<u64> {
    values.iter().map(|c| f.from_element(c)).collect()
}

/// Incremental Thiele interpolation; `confirmed` counts consecutive fresh points already reproduced.
#[derive(Clone)]
struct Thiele {
    xs: Vec<E>,
    a: Vec<E>,
    confirmed: usize,
    failed: bool,
}

impl Thiele {
    fn new() -> Self {
        Thiele {
            xs: vec![],
            a: vec![],
            confirmed: 0,
            failed: false,
        }
    }
    fn matches(&self, f: &Zp64, x: E, y: E) -> bool {
        let Some(&a0) = self.a.first() else {
            return false;
        };
        let (mut pm2, mut qm2, mut pm1, mut qm1) = (f.one(), f.zero(), a0, f.one());
        for j in 1..self.a.len() {
            let l = f.sub(&x, &self.xs[j - 1]);
            let p = f.add(&f.mul(&self.a[j], &pm1), &f.mul(&l, &pm2));
            let q = f.add(&f.mul(&self.a[j], &qm1), &f.mul(&l, &qm2));
            (pm2, qm2, pm1, qm1) = (pm1, qm1, p, q);
        }
        !f.is_zero(&qm1) && pm1 == f.mul(&y, &qm1)
    }
    fn push(&mut self, f: &Zp64, x: E, y: E) {
        if self.failed || self.confirmed >= 3 {
            return;
        }
        if self.matches(f, x, y) {
            self.confirmed += 1;
            return;
        }
        self.confirmed = 0;
        let (mut vn, mut vd) = (y, f.one());
        for j in 0..self.a.len() {
            let dd = f.sub(&vn, &f.mul(&self.a[j], &vd));
            if f.is_zero(&dd) {
                self.failed = true;
                return;
            }
            vn = f.mul(&f.sub(&x, &self.xs[j]), &vd);
            vd = dd;
        }
        self.xs.push(x);
        self.a.push(f.div(&vn, &vd));
    }
    /// Degrees (numerator, denominator) of the reduced interpolant.
    fn degrees(&self, f: &Zp64) -> (usize, usize) {
        let variable: Arc<PolyVariable> = PolyVariable::Temporary(0).into();
        let poly = |c: Vec<E>| UnivariatePolynomial::from_coefficients(f, c, variable.clone());
        // a zero factor would leave untrimmed zero coefficients in `mul_coeff`
        let times = |p: &UnivariatePolynomial<Zp64>, c: &E| {
            if f.is_zero(c) {
                p.zero()
            } else {
                p.clone().mul_coeff(c)
            }
        };
        // convergents p_j / q_j with p_j = a_j p_(j-1) + (x - x_(j-1)) p_(j-2), and likewise q_j
        let (mut pm2, mut qm2) = (poly(vec![f.one()]), poly(vec![]));
        let (mut pm1, mut qm1) = (poly(vec![self.a[0]]), poly(vec![f.one()]));
        for j in 1..self.a.len() {
            let lin = poly(vec![f.neg(&self.xs[j - 1]), f.one()]);
            let p = times(&pm1, &self.a[j]) + &lin * &pm2;
            let q = times(&qm1, &self.a[j]) + &lin * &qm2;
            pm2 = std::mem::replace(&mut pm1, p);
            qm2 = std::mem::replace(&mut qm1, q);
        }
        let g = pm1.gcd_euclidean(&qm1);
        (pm1.degree() - g.degree(), qm1.degree() - g.degree())
    }
}

#[derive(Clone, Debug, Default)]
pub struct DegreeInfo {
    /// per support column: total (num, den) degrees
    pub total: Vec<(usize, usize)>,
    /// per variable, per support column: (num, den) degrees in that variable
    pub per_var: Vec<Vec<(usize, usize)>>,
    /// F = sum r_i c_i: total and per-variable (num, den)
    pub f_total: (usize, usize),
    pub f_per_var: Vec<(usize, usize)>,
    pub weights: Vec<u64>,
    pub points: usize,
    pub bad_points: usize,
}

/// Thiele along one line base + t*dir; returns per-column degrees and F's degrees.
pub fn probe_line<O: Oracle>(
    oracle: &O,
    f: &Zp64,
    base: &[u64],
    dir: &[u64],
    weights: &[u64],
    rng: &mut Rng,
    threads: usize,
    max_points: usize,
    used: &mut usize,
    bad: &mut usize,
) -> Result<(Vec<(usize, usize)>, (usize, usize)), String> {
    let p = f.get_prime();
    let s = oracle.ncols();
    let (base, dir, weights) = (residues(f, base), residues(f, dir), residues(f, weights));
    let mut th = vec![Thiele::new(); s + 1];
    let mut batch = (2 * threads).max(8);
    let mut local = 0usize;
    while th.iter().any(|x| !x.failed && x.confirmed < 3) {
        if local >= max_points {
            return Err(format!(
                "degree probe: line not converged after {local} points"
            ));
        }
        let ts: Vec<E> = (0..batch).map(|_| f.to_element(rng.element(p))).collect();
        let points: Vec<Vec<u64>> = ts
            .iter()
            .map(|t| {
                base.iter()
                    .zip(&dir)
                    .map(|(b, d)| f.from_element(&f.add(b, &f.mul(d, t))))
                    .collect()
            })
            .collect();
        let values = eval_many(oracle, p, &points, threads);
        for (&t, v) in ts.iter().zip(values) {
            *used += 1;
            local += 1;
            let Some(v) = v else {
                *bad += 1;
                continue;
            };
            let mut fv = f.zero();
            for (k, x) in th.iter_mut().take(s).enumerate() {
                let y = f.to_element(v[k]);
                x.push(f, t, y);
                f.add_mul_assign(&mut fv, &weights[k], &y);
            }
            th[s].push(f, t, fv);
        }
        batch = (batch * 2).min(256);
    }
    if th.iter().any(|x| x.failed) {
        return Err("degree probe: Thiele breakdown (unlucky point)".into());
    }
    let mut out: Vec<(usize, usize)> = th.iter().map(|x| x.degrees(f)).collect();
    let fd = out.pop().unwrap();
    Ok((out, fd))
}

pub fn probe_degrees<O: Oracle>(
    oracle: &O,
    f: &Zp64,
    seed: u64,
    threads: usize,
    max_points_per_line: usize,
) -> Result<DegreeInfo, String> {
    let p = f.get_prime();
    let v = oracle.nvars();
    let mut rng = Rng(seed | 1);
    let weights: Vec<u64> = (0..oracle.ncols()).map(|_| rng.element(p)).collect();
    let mut info = DegreeInfo {
        weights: weights.clone(),
        ..Default::default()
    };
    let (mut used, mut bad) = (0, 0);
    for var in 0..v {
        let base: Vec<u64> = (0..v).map(|_| rng.element(p)).collect();
        let mut dir = vec![0u64; v];
        dir[var] = 1;
        let (cols, fd) = probe_line(
            oracle,
            f,
            &base,
            &dir,
            &weights,
            &mut rng,
            threads,
            max_points_per_line,
            &mut used,
            &mut bad,
        )?;
        info.per_var.push(cols);
        info.f_per_var.push(fd);
    }
    let base: Vec<u64> = (0..v).map(|_| rng.element(p)).collect();
    let dir: Vec<u64> = (0..v).map(|_| rng.element(p)).collect();
    let (cols, fd) = probe_line(
        oracle,
        f,
        &base,
        &dir,
        &weights,
        &mut rng,
        threads,
        max_points_per_line,
        &mut used,
        &mut bad,
    )?;
    info.total = cols;
    info.f_total = fd;
    info.points = used;
    info.bad_points = bad;
    Ok(info)
}

/// Exponent vectors with total degree <= total and e_v <= bound[v], graded then lexicographic.
pub fn monomials(total: usize, bound: &[usize]) -> Vec<Vec<u16>> {
    let v = bound.len();
    let mut out = Vec::new();
    for t in 0..=total {
        let mut e = vec![0u16; v];
        fn rec(i: usize, rest: usize, e: &mut Vec<u16>, bound: &[usize], out: &mut Vec<Vec<u16>>) {
            if i + 1 == e.len() {
                if rest <= bound[i] {
                    e[i] = rest as u16;
                    out.push(e.clone());
                }
                return;
            }
            for x in (0..=rest.min(bound[i])).rev() {
                e[i] = x as u16;
                rec(i + 1, rest - x, e, bound, out);
            }
        }
        if v == 0 {
            if t == 0 {
                out.push(vec![]);
            }
            continue;
        }
        rec(0, t, &mut e, bound, &mut out);
    }
    out
}

fn monomial_values(f: &Zp64, mons: &[Vec<u16>], point: &[E], maxdeg: usize) -> Vec<E> {
    let pows: Vec<Vec<E>> = point
        .iter()
        .map(|x| {
            let mut p = vec![f.one(); maxdeg + 1];
            for i in 1..=maxdeg {
                p[i] = f.mul(&p[i - 1], x);
            }
            p
        })
        .collect();
    mons.iter()
        .map(|e| {
            e.iter().enumerate().fold(f.one(), |acc, (v, &k)| {
                if k == 0 {
                    acc
                } else {
                    f.mul(&acc, &pows[v][k as usize])
                }
            })
        })
        .collect()
}

/// Kernel of a (rows x u) matrix mod p if it is exactly one-dimensional: the free column of the reduced row echelon
/// form set to one.
fn kernel_1(f: &Zp64, a: Vec<Vec<E>>, u: usize) -> Option<Vec<E>> {
    let rows = a.len();
    let mut m = Matrix::from_linear(a.concat(), rows as u32, u as u32, f.clone()).ok()?;
    let rank = m.row_reduce(u as u32);
    if rank + 1 != u {
        return None;
    }
    let pivcol: Vec<usize> = (0..rank)
        .map(|r| m[r as u32].iter().position(|c| !f.is_zero(c)))
        .collect::<Option<_>>()?;
    let free = (0..u).find(|c| !pivcol.contains(c))?;
    let mut v = vec![f.zero(); u];
    v[free] = f.one();
    for (row, &c) in pivcol.iter().enumerate() {
        v[c] = f.neg(&m[(row as u32, free as u32)]);
    }
    Some(v)
}

/// The univariate case of the common-denominator ansatz (N_F box 1..x^dn, L box 1..x^dl, k > dn + dl DISTINCT nodes):
/// the L part of the kernel of the rows [x_i^a | -F_i x_i^b] up to a scalar if that kernel is exactly one-dimensional,
/// otherwise None; after the caller's normalization the same answer as [`kernel_1`] on those rows.
///
/// The kernel is {(N, L): N(x_i) = F_i L(x_i)} = {(N, L): N = G L mod M} with M = prod (x - x_i) and G the
/// interpolant of the F_i. Let (r_j, t_j) be the first row of the extended Euclidean algorithm of (M, G) with
/// deg r_j <= dn. Every solution with deg N <= dn, deg L <= dl is alpha (r_j, t_j) for a polynomial alpha: a solution
/// has deg N + deg L < k = deg M, so it is a multiple of the EEA row selected by deg N (von zur Gathen and Gerhard,
/// Modern Computer Algebra, Lemma 5.15), and a later row has deg t > k - 1 - dn >= dl (Lemma 3.15: deg t_i =
/// k - deg r_(i-1)). Conversely every such multiple is a solution. Hence the kernel dimension is
/// min(dn - deg r_j, dl - deg t_j) + 1 (with dn - deg 0 = infinity) when deg t_j <= dl, else 0, and the kernel
/// vector is (r_j, t_j). O(k^2): one Vandermonde system for G and M, one EEA, instead of the O(k uf^2) reduction.
fn univariate_denominator(f: &Zp64, nodes: &[E], fv: &[E], dn: usize, dl: usize) -> Option<Vec<E>> {
    let k = nodes.len();
    if k <= dn + dl {
        return None;
    }
    let vandermonde = VandermondeMatrix::new(f, nodes).ok()?;
    let variable: Arc<PolyVariable> = PolyVariable::Temporary(0).into();
    let g =
        UnivariatePolynomial::from_coefficients(f, vandermonde.solve(fv).ok()?, variable.clone());
    // M = x^k - (the interpolant of x^k at the nodes)
    let powers: Vec<E> = nodes.iter().map(|x| f.pow(x, k as u64)).collect();
    let mut m: Vec<E> = vandermonde
        .solve(&powers)
        .ok()?
        .iter()
        .map(|c| f.neg(c))
        .collect();
    m.push(f.one());
    let (mut r0, mut r1) = (UnivariatePolynomial::from_coefficients(f, m, variable), g);
    let (mut t0, mut t1) = (r1.zero(), r1.one());
    while !r1.is_zero() && r1.degree() > dn {
        let (q, r) = r0.quot_rem(&r1);
        let t = t0 - &q * &t1;
        r0 = std::mem::replace(&mut r1, r);
        t0 = std::mem::replace(&mut t1, t);
    }
    let dt = t1.degree();
    let free = if r1.is_zero() {
        dl.checked_sub(dt)
    } else {
        dl.checked_sub(dt).map(|s| s.min(dn - r1.degree()))
    };
    if free != Some(0) {
        return None;
    }
    let mut l = t1.coefficients().to_vec();
    l.resize(dl + 1, f.zero());
    Some(l)
}

/// Solve V X = Y (V: k x u with k >= u, full column rank) for all right-hand sides at once by one row reduction of
/// [V | Y]; the k-u extra rows must be consistent. Returns X (u rows x m columns) or None.
fn solve_multi(f: &Zp64, v: Vec<Vec<E>>, y: Vec<Vec<E>>, u: usize) -> Option<Vec<Vec<E>>> {
    let k = v.len();
    let m = y.first().map_or(0, Vec::len);
    let data: Vec<E> = v
        .into_iter()
        .zip(y)
        .flat_map(|(vr, yr)| vr.into_iter().chain(yr))
        .collect();
    let mut a = Matrix::from_linear(data, k as u32, (u + m) as u32, f.clone()).ok()?;
    if (a.partial_row_reduce(u as u32) as usize) < u {
        return None;
    }
    // below the u pivot rows the V part is zero: the Y part is the residual of the extra rows
    if (u..k).any(|r| a[r as u32][u..].iter().any(|c| !f.is_zero(c))) {
        return None;
    }
    a.back_substitution(u as u32);
    Some((0..u).map(|r| a[r as u32][u..].to_vec()).collect())
}

/// Whether a monomial box is 1, x, ..., x^(u-1) in one variable, u >= 1 (sample matrix = Vandermonde matrix of the
/// nodes).
fn univariate_box(mons: &[Vec<u16>]) -> bool {
    !mons.is_empty()
        && mons
            .iter()
            .enumerate()
            .all(|(j, e)| e.len() == 1 && e[0] as usize == j)
}

/// The univariate case of [`solve_multi`]: V[i][j] = nodes[i]^j for j < u. Returns the m coefficient vectors (one per
/// column of Y, ascending degree) or None, under the same contract: None iff V has rank < u (fewer than u distinct
/// nodes) or some row is inconsistent. The u x u system on the first u distinct nodes is solved in Lagrange form,
/// sum_i y_i w_i M(T) / (T - x_i), for all columns at once: `VandermondeMatrix` gives the weights w_i = 1 / M'(x_i)
/// (`transpose().solve` of the last unit vector) and the master polynomial M = T^u - (interpolant of x^u) in O(u^2);
/// each quotient M(T) / (T - x_i) is then formed once and added, scaled, to every column: u^2 m multiply-adds, half
/// the work of one `VandermondeMatrix::solve` per column. Every other row, a repeated node included, must then agree.
/// Columns go in tiles of about 2^16 / u, so that one tile of every coefficient row (about 512 KiB) stays in a core's
/// L2 while all u nodes, and then all extra rows, pass over it.
fn solve_vandermonde(f: &Zp64, nodes: &[E], y: &[Vec<E>], u: usize) -> Option<Vec<Vec<E>>> {
    solve_vandermonde_in_tiles(f, nodes, y, u, (65536 / u.max(1)).max(8))
}

/// [`solve_vandermonde`] with a given tile width (columns per pass).
fn solve_vandermonde_in_tiles(
    f: &Zp64,
    nodes: &[E],
    y: &[Vec<E>],
    u: usize,
    tile: usize,
) -> Option<Vec<Vec<E>>> {
    let m = y.first().map_or(0, Vec::len);
    if u == 0 {
        // the dense contract for an empty box: consistent iff every value is zero
        return y
            .iter()
            .flatten()
            .all(|v| f.is_zero(v))
            .then(|| vec![Vec::new(); m]);
    }
    let mut seen = HashSet::with_capacity(u);
    let (mut basis, mut rest) = (Vec::with_capacity(u), Vec::new());
    for (i, x) in nodes.iter().enumerate() {
        if basis.len() < u && seen.insert(*x) {
            basis.push(i);
        } else {
            rest.push(i);
        }
    }
    if basis.len() < u {
        return None;
    }
    let square: Vec<E> = basis.iter().map(|&i| nodes[i]).collect();
    let vandermonde = VandermondeMatrix::new(f, &square).ok()?;
    let mut last = vec![f.zero(); u];
    last[u - 1] = f.one();
    let weights = vandermonde.transpose().solve(&last).ok()?;
    let powers: Vec<E> = square.iter().map(|x| f.pow(x, u as u64)).collect();
    let interpolant = vandermonde.solve(&powers).ok()?;
    // rows[j][c]: coefficient j of column c
    let mut rows = vec![vec![f.zero(); m]; u];
    let tile = tile.clamp(1, m.max(1));
    let (mut scaled, mut at) = (vec![f.zero(); tile], vec![f.zero(); tile]);
    for c0 in (0..m).step_by(tile) {
        let c1 = (c0 + tile).min(m);
        let (scaled, at) = (&mut scaled[..c1 - c0], &mut at[..c1 - c0]);
        for ((&i, x), w) in basis.iter().zip(&square).zip(&weights) {
            for (s, v) in scaled.iter_mut().zip(&y[i][c0..c1]) {
                *s = f.mul(w, v);
            }
            // synthetic division of M by T - x from the top: q_(u-1) = 1, q_(j-1) = M_j + x q_j = x q_j - interpolant_j
            let mut q = f.one();
            for j in (0..u).rev() {
                for (r, s) in rows[j][c0..c1].iter_mut().zip(scaled.iter()) {
                    f.add_mul_assign(r, &q, s);
                }
                if j > 0 {
                    q = f.sub(&f.mul(x, &q), &interpolant[j]);
                }
            }
        }
        for &i in &rest {
            let x = nodes[i];
            at.copy_from_slice(&rows[u - 1][c0..c1]);
            for row in rows[..u - 1].iter().rev() {
                for (a, r) in at.iter_mut().zip(&row[c0..c1]) {
                    *a = f.add(&f.mul(&*a, &x), r);
                }
            }
            if at[..] != y[i][c0..c1] {
                return None;
            }
        }
    }
    Some(
        (0..m)
            .map(|c| rows.iter().map(|row| row[c]).collect())
            .collect(),
    )
}

/// The reconstructed row in one prime: common denominator L and numerators P_i (coefficients over the monomial boxes).
pub struct PrimeImage {
    pub l: Vec<u64>,
    pub p: Vec<Vec<u64>>,
    pub points: usize,
    pub bad_points: usize,
}

pub struct Boxes {
    pub l_mons: Vec<Vec<u16>>,
    pub nf_mons: Vec<Vec<u16>>,
    pub p_mons: Vec<Vec<u16>>,
    pub maxdeg: usize,
}

pub fn boxes(info: &DegreeInfo) -> Boxes {
    let v = info.f_per_var.len();
    let l_total = info.f_total.1;
    let l_bound: Vec<usize> = info.f_per_var.iter().map(|x| x.1).collect();
    let nf_mons = monomials(
        info.f_total.0,
        &info.f_per_var.iter().map(|x| x.0).collect::<Vec<_>>(),
    );
    let l_mons = monomials(l_total, &l_bound);
    // P_i = N_i * (L / D_i): total <= n_i - m_i + deg L; per variable <= n_iv - m_iv + deg_v L
    let p_total = info
        .total
        .iter()
        .map(|&(n, m)| (n + l_total).saturating_sub(m))
        .max()
        .unwrap_or(0);
    let p_bound: Vec<usize> = (0..v)
        .map(|var| {
            info.per_var[var]
                .iter()
                .map(|&(n, m)| (n + l_bound[var]).saturating_sub(m))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let p_mons = monomials(p_total, &p_bound);
    let maxdeg = [info.f_total.0, l_total, p_total]
        .into_iter()
        .max()
        .unwrap();
    Boxes {
        l_mons,
        nf_mons,
        p_mons,
        maxdeg,
    }
}

/// Dense-ansatz limit (unknowns of one elimination): above it the cubic solve and the sample count are impractical.
pub const MAX_BOX: usize = 4000;

/// One prime image. `norm` = index of the L monomial whose coefficient is fixed to 1 (chosen at the first prime).
pub fn prime_image<O: Oracle>(
    oracle: &O,
    f: &Zp64,
    b: &Boxes,
    weights: &[u64],
    norm: &mut Option<usize>,
    seed: u64,
    threads: usize,
) -> Result<PrimeImage, String> {
    let prime = f.get_prime();
    let v = oracle.nvars();
    let uf = b.nf_mons.len() + b.l_mons.len();
    if uf > MAX_BOX || b.p_mons.len() > MAX_BOX {
        return Err(format!(
            "dense box too large (L {} + NF {} unknowns, P {} monomials; limit {MAX_BOX}): the row needs a sparse/factored reconstruction",
            b.l_mons.len(),
            b.nf_mons.len(),
            b.p_mons.len()
        ));
    }
    let need = uf.max(b.p_mons.len()) + 8;
    let mut rng = Rng(seed | 1);
    let mut pts: Vec<Vec<u64>> = Vec::new();
    let mut vals: Vec<Vec<u64>> = Vec::new();
    let mut bad = 0usize;
    let mut total = 0usize;
    while pts.len() < need {
        let want = need - pts.len();
        let cand: Vec<Vec<u64>> = (0..want)
            .map(|_| (0..v).map(|_| rng.element(prime)).collect())
            .collect();
        for (x, y) in cand.iter().zip(eval_many(oracle, prime, &cand, threads)) {
            total += 1;
            match y {
                Some(y) => {
                    pts.push(x.clone());
                    vals.push(y);
                }
                None => bad += 1,
            }
        }
        if total > 4 * need + 64 {
            return Err(format!("too many unusable points ({bad} of {total})"));
        }
    }
    let xs: Vec<Vec<E>> = pts.iter().map(|x| residues(f, x)).collect();
    let ys: Vec<Vec<E>> = vals.iter().map(|y| residues(f, y)).collect();
    let weights = residues(f, weights);
    // (a) common denominator from F = sum w_i c_i: rows [N_F monomials | -F * L monomials]
    let fv: Vec<E> = ys
        .iter()
        .map(|y| {
            let mut fv = f.zero();
            for (c, w) in y.iter().zip(&weights) {
                f.add_mul_assign(&mut fv, c, w);
            }
            fv
        })
        .collect();
    let nodes: Option<Vec<E>> = (univariate_box(&b.nf_mons) && univariate_box(&b.l_mons))
        .then(|| xs.iter().map(|x| x[0]).collect())
        .filter(|nodes: &Vec<E>| nodes.iter().collect::<HashSet<_>>().len() == nodes.len());
    let l = if let Some(nodes) = &nodes {
        univariate_denominator(f, nodes, &fv, b.nf_mons.len() - 1, b.l_mons.len() - 1)
    } else {
        let a: Vec<Vec<E>> = xs
            .iter()
            .zip(&fv)
            .map(|(x, fv)| {
                let mut row = monomial_values(f, &b.nf_mons, x, b.maxdeg);
                row.extend(
                    monomial_values(f, &b.l_mons, x, b.maxdeg)
                        .into_iter()
                        .map(|m| f.neg(&f.mul(fv, &m))),
                );
                row
            })
            .collect();
        kernel_1(f, a, uf).map(|kernel| kernel[b.nf_mons.len()..].to_vec())
    };
    let mut l = l.ok_or("common-denominator ansatz: kernel is not one-dimensional")?;
    let j = match *norm {
        Some(j) => j,
        None => {
            let j = l
                .iter()
                .position(|c| !f.is_zero(c))
                .ok_or("zero common denominator")?;
            *norm = Some(j);
            j
        }
    };
    if f.is_zero(&l[j]) {
        return Err("normalization monomial vanishes in this prime".into());
    }
    let iv = f.inv(&l[j]);
    for c in l.iter_mut() {
        *c = f.mul(&*c, &iv);
    }
    // (b) P_i = c_i * L in the shared box, all columns at once
    let y: Vec<Vec<E>> = xs
        .iter()
        .zip(&ys)
        .map(|(x, row)| {
            let mut lv = f.zero();
            for (m, c) in monomial_values(f, &b.l_mons, x, b.maxdeg).iter().zip(&l) {
                f.add_mul_assign(&mut lv, m, c);
            }
            row.iter().map(|c| f.mul(c, &lv)).collect()
        })
        .collect();
    let u = b.p_mons.len();
    let p = if univariate_box(&b.p_mons) {
        let nodes: Vec<E> = xs.iter().map(|x| x[0]).collect();
        solve_vandermonde(f, &nodes, &y, u)
    } else {
        let vmat: Vec<Vec<E>> = xs
            .iter()
            .map(|x| monomial_values(f, &b.p_mons, x, b.maxdeg))
            .collect();
        // transpose: per column coefficient vector
        solve_multi(f, vmat, y, u).map(|sol| {
            (0..oracle.ncols())
                .map(|i| sol.iter().map(|row| row[i]).collect())
                .collect()
        })
    }
    .ok_or("numerator box: singular or inconsistent sample system")?;
    Ok(PrimeImage {
        l: standard(f, &l),
        p: p.iter().map(|c| standard(f, c)).collect(),
        points: total,
        bad_points: bad,
    })
}

/// CRT accumulator over primes with rational reconstruction.
pub struct Lift {
    pub residues: Vec<Integer>,
    pub modulus: Integer,
    pub primes: Vec<u64>,
    pub candidate: Option<Vec<Rational>>,
}

impl Lift {
    pub fn new() -> Self {
        Lift {
            residues: vec![],
            modulus: Integer::one(),
            primes: vec![],
            candidate: None,
        }
    }
    fn flatten(img: &PrimeImage) -> Vec<u64> {
        let mut v = img.l.clone();
        for c in &img.p {
            v.extend_from_slice(c);
        }
        v
    }
    /// Add one prime image; returns true when a candidate reconstructed from the earlier primes is confirmed by it.
    pub fn add(&mut self, p: u64, img: &PrimeImage) -> bool {
        let flat = Self::flatten(img);
        let f = Zp64::new(p);
        if let Some(c) = &self.candidate {
            if c.len() == flat.len()
                && c.iter()
                    .zip(&flat)
                    .all(|(q, &r)| rational_residue(&f, q) == Some(f.to_element(r)))
            {
                self.primes.push(p);
                return true;
            }
        }
        let pi = Integer::from(p);
        if self.primes.is_empty() {
            self.residues = flat.iter().map(|&r| Integer::from(r)).collect();
        } else {
            self.residues = self
                .residues
                .iter()
                .zip(&flat)
                .map(|(a, &r)| {
                    Integer::chinese_remainder(
                        Integer::from(r),
                        a.clone(),
                        pi.clone(),
                        self.modulus.clone(),
                    )
                })
                .collect();
        }
        self.modulus = &self.modulus * &pi;
        self.primes.push(p);
        let rec: Result<Vec<Rational>, _> = self
            .residues
            .iter()
            .map(|r| Rational::maximal_quotient_reconstruction(r, &self.modulus, None))
            .collect();
        self.candidate = rec.ok();
        false
    }
}

/// q mod p, or None when p divides the denominator.
fn rational_residue(f: &Zp64, q: &Rational) -> Option<E> {
    let d = q.denominator_ref().to_finite_field(f);
    (!f.is_zero(&d)).then(|| f.div(&q.numerator_ref().to_finite_field(f), &d))
}

/// Primes just below 2^62 (Miller-Rabin via Symbolica's Integer::is_prime), descending.
pub fn primes_below_2_62(count: usize, skip: usize) -> Vec<u64> {
    let mut out = Vec::new();
    let mut n: u64 = (1u64 << 62) - 57;
    let mut seen = 0;
    while out.len() < count {
        if Integer::from(n).is_prime(20) {
            if seen >= skip {
                out.push(n);
            }
            seen += 1;
        }
        n -= 2;
    }
    out
}

/// Evaluate a reconstructed coefficient vector (rationals) at a point mod p: returns the column values c_i = P_i / L.
pub fn eval_rational_row(
    f: &Zp64,
    b: &Boxes,
    coeffs: &[Rational],
    point: &[u64],
) -> Option<Vec<u64>> {
    let x = residues(f, point);
    let lm = monomial_values(f, &b.l_mons, &x, b.maxdeg);
    let pm = monomial_values(f, &b.p_mons, &x, b.maxdeg);
    let nl = b.l_mons.len();
    let mut lv = f.zero();
    for (m, q) in lm.iter().zip(&coeffs[..nl]) {
        f.add_mul_assign(&mut lv, m, &rational_residue(f, q)?);
    }
    if f.is_zero(&lv) {
        return None;
    }
    let il = f.inv(&lv);
    let np = b.p_mons.len();
    let ncols = (coeffs.len() - nl) / np;
    let mut out = Vec::with_capacity(ncols);
    for i in 0..ncols {
        let mut s = f.zero();
        for (m, q) in pm.iter().zip(&coeffs[nl + i * np..nl + (i + 1) * np]) {
            if !q.is_zero() {
                f.add_mul_assign(&mut s, m, &rational_residue(f, q)?);
            }
        }
        out.push(f.from_element(&f.mul(&s, &il)));
    }
    Some(out)
}

#[cfg(test)]
mod tests;
