//! Kernel tests of the sampled reconstruction: the univariate Vandermonde path against the dense row reduction (same
//! solutions, same refusals), the one-dimensional kernel, Thiele degrees, and whole reconstructions in one and two
//! variables.

use super::*;

fn field(skip: usize) -> Zp64 {
    Zp64::new(primes_below_2_62(1, skip)[0])
}

fn random_elements(f: &Zp64, rng: &mut Rng, n: usize) -> Vec<E> {
    (0..n)
        .map(|_| f.to_element(rng.element(f.get_prime())))
        .collect()
}

fn horner(f: &Zp64, coefficients: &[E], x: &E) -> E {
    coefficients
        .iter()
        .rev()
        .fold(f.zero(), |acc, c| f.add(&f.mul(&acc, x), c))
}

/// Sample rows Y[i][c] = X_c(nodes[i]) for coefficient vectors X_c (ascending degree).
fn sample_rows(f: &Zp64, nodes: &[E], columns: &[Vec<E>]) -> Vec<Vec<E>> {
    nodes
        .iter()
        .map(|x| columns.iter().map(|c| horner(f, c, x)).collect())
        .collect()
}

/// The dense path on the same univariate system, transposed to one coefficient vector per column.
fn dense(f: &Zp64, nodes: &[E], y: &[Vec<E>], u: usize) -> Option<Vec<Vec<E>>> {
    let mons = monomials(u - 1, &[u - 1]);
    assert!(univariate_box(&mons));
    let v: Vec<Vec<E>> = nodes
        .iter()
        .map(|x| monomial_values(f, &mons, std::slice::from_ref(x), u - 1))
        .collect();
    let m = y.first().map_or(0, Vec::len);
    solve_multi(f, v, y.to_vec(), u).map(|sol| {
        (0..m)
            .map(|c| sol.iter().map(|row| row[c]).collect())
            .collect()
    })
}

#[test]
fn vandermonde_path_equals_the_dense_solve() {
    let f = field(0);
    let mut rng = Rng(20261212 | 1);
    for u in [1, 2, 3, 17, 64] {
        for m in [0, 1, 5] {
            for extra in [0, 1, 8] {
                let nodes = random_elements(&f, &mut rng, u + extra);
                let x: Vec<Vec<E>> = (0..m).map(|_| random_elements(&f, &mut rng, u)).collect();
                let y = sample_rows(&f, &nodes, &x);
                let fast = solve_vandermonde(&f, &nodes, &y, u);
                assert_eq!(fast.as_ref(), Some(&x), "u {u} m {m} extra {extra}");
                assert_eq!(dense(&f, &nodes, &y, u), fast, "u {u} m {m} extra {extra}");
            }
        }
    }
}

#[test]
fn an_inconsistent_row_is_refused_by_both_paths() {
    let f = field(1);
    let mut rng = Rng(7);
    for (u, extra) in [(1, 1), (4, 1), (33, 8)] {
        let nodes = random_elements(&f, &mut rng, u + extra);
        let x: Vec<Vec<E>> = (0..3).map(|_| random_elements(&f, &mut rng, u)).collect();
        let clean = sample_rows(&f, &nodes, &x);
        // one wrong value in an extra row, in a square row, in the last column
        for (row, col) in [(u, 0), (u + extra - 1, 2), (0, 1), (u - 1, 2)] {
            let mut y = clean.clone();
            y[row][col] = f.add(&y[row][col], &f.one());
            assert_eq!(
                solve_vandermonde(&f, &nodes, &y, u),
                None,
                "u {u} row {row}"
            );
            assert_eq!(dense(&f, &nodes, &y, u), None, "u {u} row {row}");
        }
    }
    // without extra rows a wrong value is a different, consistent system: both paths give the same other solution
    let nodes = random_elements(&f, &mut rng, 5);
    let x: Vec<Vec<E>> = (0..2).map(|_| random_elements(&f, &mut rng, 5)).collect();
    let mut y = sample_rows(&f, &nodes, &x);
    y[2][1] = f.add(&y[2][1], &f.one());
    let fast = solve_vandermonde(&f, &nodes, &y, 5).unwrap();
    assert_ne!(fast, x);
    assert_eq!(dense(&f, &nodes, &y, 5), Some(fast));
}

#[test]
fn repeated_nodes_follow_the_rank_contract() {
    let f = field(2);
    let mut rng = Rng(99);
    let u = 6;
    let x: Vec<Vec<E>> = (0..2).map(|_| random_elements(&f, &mut rng, u)).collect();
    let mut nodes = random_elements(&f, &mut rng, u + 3);
    // a repeat inside the first u rows: the next distinct node completes the square system
    nodes[3] = nodes[1];
    let y = sample_rows(&f, &nodes, &x);
    assert_eq!(solve_vandermonde(&f, &nodes, &y, u).as_ref(), Some(&x));
    assert_eq!(dense(&f, &nodes, &y, u).as_ref(), Some(&x));
    // the repeated node with another value is inconsistent
    let mut wrong = y.clone();
    wrong[3][0] = f.add(&wrong[3][0], &f.one());
    assert_eq!(solve_vandermonde(&f, &nodes, &wrong, u), None);
    assert_eq!(dense(&f, &nodes, &wrong, u), None);
    // fewer than u distinct nodes: rank < u
    let mut few = nodes.clone();
    for i in u - 1..few.len() {
        few[i] = few[0];
    }
    let y = sample_rows(&f, &few, &x);
    assert_eq!(solve_vandermonde(&f, &few, &y, u), None);
    assert_eq!(dense(&f, &few, &y, u), None);
}

/// The weights come from `VandermondeMatrix::transpose().solve`, which has separate branches for a zero node (no
/// shift) and for geometric nodes (at least 32, x_i = a r^i): each must give the dense solution.
#[test]
fn zero_and_geometric_nodes_give_the_dense_solution() {
    let f = field(3);
    let mut rng = Rng(31337);
    let (a, r) = (
        f.to_element(rng.element(f.get_prime())),
        f.to_element(rng.element(f.get_prime())),
    );
    let geometric: Vec<E> = (0..40u64).map(|i| f.mul(&a, &f.pow(&r, i))).collect();
    let mut zero = random_elements(&f, &mut rng, 12);
    zero[4] = f.zero();
    let mut both = geometric.clone();
    both.push(f.zero());
    for (nodes, u) in [
        (&geometric, 40),
        (&geometric, 33),
        (&zero, 12),
        (&zero, 7),
        (&both, 41),
        (&both, 38),
    ] {
        let x: Vec<Vec<E>> = (0..3).map(|_| random_elements(&f, &mut rng, u)).collect();
        let y = sample_rows(&f, nodes, &x);
        assert_eq!(
            solve_vandermonde(&f, nodes, &y, u).as_ref(),
            Some(&x),
            "u {u}"
        );
        assert_eq!(dense(&f, nodes, &y, u).as_ref(), Some(&x), "u {u}");
    }
    // an empty box: consistent iff every value is zero, as in the dense solve (no unknowns, 3 rows, 2 columns)
    let empty = |y: &[Vec<E>]| {
        solve_multi(&f, vec![Vec::new(); 3], y.to_vec(), 0).map(|sol| {
            (0..2)
                .map(|c| sol.iter().map(|row| row[c]).collect())
                .collect::<Vec<Vec<E>>>()
        })
    };
    let mut y = vec![vec![f.zero(); 2]; 3];
    assert_eq!(
        solve_vandermonde(&f, &zero[..3], &y, 0),
        Some(vec![Vec::new(); 2])
    );
    assert_eq!(empty(&y), Some(vec![Vec::new(); 2]));
    y[1][0] = f.one();
    assert_eq!(solve_vandermonde(&f, &zero[..3], &y, 0), None);
    assert_eq!(empty(&y), None);
}

/// Several column tiles, the last one partial: the one-pass solution, and the dense refusals of a wrong value in the
/// first tile, the last tile, or a square-block row.
#[test]
fn column_tiles_give_the_one_pass_result() {
    let f = field(4);
    let mut rng = Rng(4242);
    let (u, m, extra) = (9, 21, 5);
    let nodes = random_elements(&f, &mut rng, u + extra);
    let x: Vec<Vec<E>> = (0..m).map(|_| random_elements(&f, &mut rng, u)).collect();
    let y = sample_rows(&f, &nodes, &x);
    assert_eq!(dense(&f, &nodes, &y, u).as_ref(), Some(&x));
    for tile in [1, 2, 8, 20, 21, 64] {
        let tiled = solve_vandermonde_in_tiles(&f, &nodes, &y, u, tile);
        assert_eq!(tiled.as_ref(), Some(&x), "tile {tile}");
        for (row, col) in [(u + 2, m - 1), (u, 0), (3, 17)] {
            let mut wrong = y.clone();
            wrong[row][col] = f.add(&wrong[row][col], &f.one());
            assert_eq!(
                solve_vandermonde_in_tiles(&f, &nodes, &wrong, u, tile),
                dense(&f, &nodes, &wrong, u),
                "tile {tile} row {row} col {col}"
            );
        }
    }
}

#[test]
fn only_one_variable_boxes_from_degree_zero_take_the_vandermonde_path() {
    assert!(univariate_box(&monomials(4, &[7])));
    assert!(univariate_box(&monomials(7, &[4])));
    assert!(univariate_box(&[vec![0]]));
    assert!(!univariate_box(&[]));
    assert!(!univariate_box(&[vec![0], vec![2]]));
    assert!(!univariate_box(&[vec![1], vec![2]]));
    assert!(!univariate_box(&monomials(1, &[1, 1])));
    assert!(!univariate_box(&monomials(0, &[0, 0])));
}

/// Rows [x^a (a <= dn) | -F x^b (b <= dl)] of F = n / l at the nodes.
fn ansatz_rows(f: &Zp64, n: &[E], l: &[E], dn: usize, dl: usize, nodes: &[E]) -> Vec<Vec<E>> {
    let maxdeg = dn.max(dl);
    nodes
        .iter()
        .map(|x| {
            let fv = f.div(&horner(f, n, x), &horner(f, l, x));
            let mut row =
                monomial_values(f, &monomials(dn, &[dn]), std::slice::from_ref(x), maxdeg);
            row.extend(
                monomial_values(f, &monomials(dl, &[dl]), std::slice::from_ref(x), maxdeg)
                    .into_iter()
                    .map(|m| f.neg(&f.mul(&fv, &m))),
            );
            row
        })
        .collect()
}

#[test]
fn kernel_1_finds_the_common_denominator_and_refuses_other_dimensions() {
    let f = field(3);
    let mut rng = Rng(5);
    let (dn, dl) = (5, 3);
    let n = random_elements(&f, &mut rng, dn + 1);
    let l = random_elements(&f, &mut rng, dl + 1);
    let nodes = random_elements(&f, &mut rng, dn + dl + 2 + 8);
    let a = ansatz_rows(&f, &n, &l, dn, dl, &nodes);
    let v = kernel_1(&f, a.clone(), dn + dl + 2).unwrap();
    for row in &a {
        let dot = row
            .iter()
            .zip(&v)
            .fold(f.zero(), |acc, (r, c)| f.add(&acc, &f.mul(r, c)));
        assert!(f.is_zero(&dot));
    }
    // proportional to (n, l)
    let scale = f.div(&v[0], &n[0]);
    let expected: Vec<E> = n.iter().chain(&l).map(|c| f.mul(c, &scale)).collect();
    assert_eq!(v, expected);
    // one degree too many on both sides: two-dimensional kernel; one too few in the numerator: none
    assert_eq!(
        kernel_1(
            &f,
            ansatz_rows(&f, &n, &l, dn + 1, dl + 1, &nodes),
            dn + dl + 4
        ),
        None
    );
    assert_eq!(
        kernel_1(&f, ansatz_rows(&f, &n, &l, dn - 1, dl, &nodes), dn + dl + 1),
        None
    );
}

/// The first nonzero coefficient one (the normalization `prime_image` applies to L).
fn normalized(f: &Zp64, l: &[E]) -> Option<Vec<E>> {
    let j = l.iter().position(|c| !f.is_zero(c))?;
    let iv = f.inv(&l[j]);
    Some(l.iter().map(|c| f.mul(c, &iv)).collect())
}

#[test]
fn univariate_denominator_equals_kernel_1_on_every_outcome() {
    let f = field(5);
    let mut rng = Rng(8675309);
    let mut outcomes = [0usize; 2];
    for trial in 0..300 {
        let (dn, dl) = ((rng.next() % 12) as usize, (rng.next() % 8) as usize);
        let k = dn + dl + 2 + (rng.next() % 10) as usize;
        let nodes = random_elements(&f, &mut rng, k);
        // true degrees one below, at or one above the box
        let tn = (dn + (rng.next() % 3) as usize).saturating_sub(1);
        let tl = (dl + (rng.next() % 3) as usize).saturating_sub(1);
        let mut n = random_elements(&f, &mut rng, tn + 1);
        let mut l = random_elements(&f, &mut rng, tl + 1);
        match trial % 7 {
            // a common linear factor: the reduced degrees drop by one
            0 => {
                let c = random_elements(&f, &mut rng, 1)[0];
                let times = |a: &[E]| {
                    let mut out = vec![f.zero(); a.len() + 1];
                    for (i, ai) in a.iter().enumerate() {
                        out[i + 1] = f.add(&out[i + 1], ai);
                        out[i] = f.sub(&out[i], &f.mul(ai, &c));
                    }
                    out
                };
                n = times(&n);
                l = times(&l);
            }
            // F = 0
            1 => n = vec![f.zero()],
            _ => {}
        }
        let mut fv: Vec<E> = nodes
            .iter()
            .map(|x| f.div(&horner(&f, &n, x), &horner(&f, &l, x)))
            .collect();
        if trial % 5 == 4 {
            let i = (rng.next() % k as u64) as usize;
            fv[i] = f.add(&fv[i], &f.one());
        }
        let rows: Vec<Vec<E>> = nodes
            .iter()
            .zip(&fv)
            .map(|(x, v)| {
                let x = std::slice::from_ref(x);
                let mut row = monomial_values(&f, &monomials(dn, &[dn]), x, dn.max(dl));
                row.extend(
                    monomial_values(&f, &monomials(dl, &[dl]), x, dn.max(dl))
                        .into_iter()
                        .map(|m| f.neg(&f.mul(v, &m))),
                );
                row
            })
            .collect();
        let dense = kernel_1(&f, rows, dn + dl + 2).and_then(|v| normalized(&f, &v[dn + 1..]));
        let fast = univariate_denominator(&f, &nodes, &fv, dn, dl).and_then(|v| normalized(&f, &v));
        assert_eq!(
            fast, dense,
            "trial {trial}: dn {dn} dl {dl} k {k} tn {tn} tl {tl}"
        );
        outcomes[usize::from(dense.is_some())] += 1;
    }
    assert!(outcomes[0] > 30 && outcomes[1] > 30, "{outcomes:?}");
}

/// Columns n_c(x) / d_c(x) with integer coefficients in ascending degree.
struct Univariate {
    cols: Vec<(Vec<i64>, Vec<i64>)>,
}

impl Oracle for Univariate {
    fn nvars(&self) -> usize {
        1
    }
    fn ncols(&self) -> usize {
        self.cols.len()
    }
    fn eval(&self, p: u64, point: &[u64]) -> Option<Vec<u64>> {
        let f = Zp64::new(p);
        let x = f.to_element(point[0]);
        let ev = |c: &[i64]| {
            let c: Vec<E> = c
                .iter()
                .map(|&k| Integer::from(k).to_finite_field(&f))
                .collect();
            horner(&f, &c, &x)
        };
        self.cols
            .iter()
            .map(|(n, d)| {
                let dv = ev(d);
                (!f.is_zero(&dv)).then(|| f.from_element(&f.div(&ev(n), &dv)))
            })
            .collect()
    }
}

/// Columns sum n_ab x^a y^b / sum d_ab x^a y^b with integer coefficients.
struct Bivariate {
    cols: Vec<(Vec<((u64, u64), i64)>, Vec<((u64, u64), i64)>)>,
}

impl Oracle for Bivariate {
    fn nvars(&self) -> usize {
        2
    }
    fn ncols(&self) -> usize {
        self.cols.len()
    }
    fn eval(&self, p: u64, point: &[u64]) -> Option<Vec<u64>> {
        let f = Zp64::new(p);
        let (x, y) = (f.to_element(point[0]), f.to_element(point[1]));
        let ev = |terms: &[((u64, u64), i64)]| {
            terms.iter().fold(f.zero(), |acc, &((a, b), k)| {
                let term = f.mul(&f.pow(&x, a), &f.pow(&y, b));
                f.add(&acc, &f.mul(&term, &Integer::from(k).to_finite_field(&f)))
            })
        };
        self.cols
            .iter()
            .map(|(n, d)| {
                let dv = ev(d);
                (!f.is_zero(&dv)).then(|| f.from_element(&f.div(&ev(n), &dv)))
            })
            .collect()
    }
}

/// The engine's loop (probe, boxes, prime images, CRT until the next prime confirms), then 6 fresh points of a fresh
/// prime against the oracle.
fn reconstruct_and_check<O: Oracle>(oracle: &O, seed: u64) -> (Boxes, Vec<Rational>) {
    let primes = primes_below_2_62(14, 0);
    let mut rng = Rng(seed | 1);
    let info = probe_degrees(oracle, &Zp64::new(primes[0]), rng.next(), 2, 4000).unwrap();
    let b = boxes(&info);
    let mut lift = Lift::new();
    let mut norm = None;
    let mut confirmed = false;
    for &p in primes.iter().take(12) {
        let f = Zp64::new(p);
        let weights: Vec<u64> = info.weights.iter().map(|&w| w % p).collect();
        let image = prime_image(oracle, &f, &b, &weights, &mut norm, rng.next(), 2).unwrap();
        if lift.add(p, &image) {
            confirmed = true;
            break;
        }
    }
    assert!(confirmed);
    let coeffs = lift.candidate.unwrap();
    let vp = primes_below_2_62(1, 40)[0];
    let fv = Zp64::new(vp);
    for _ in 0..6 {
        let x: Vec<u64> = (0..oracle.nvars()).map(|_| rng.element(vp)).collect();
        assert_eq!(eval_rational_row(&fv, &b, &coeffs, &x), oracle.eval(vp, &x));
    }
    (b, coeffs)
}

#[test]
fn univariate_row_is_reconstructed_exactly_through_the_vandermonde_path() {
    // (a + x) / (1 + x): L = 1 + x (constant term one), P = a + x
    let a = 4_611_686_018_427_387_847i64 / 3;
    let toy = Univariate {
        cols: vec![(vec![a, 1], vec![1, 1])],
    };
    let (b, coeffs) = reconstruct_and_check(&toy, 11);
    assert!(univariate_box(&b.p_mons));
    let q = |n: i64| Rational::from(n);
    assert_eq!(coeffs, vec![q(1), q(1), q(a), q(1)]);
    // degree 0, a zero column, degree 1, unshared denominators and a cancelling factor
    let toy = Univariate {
        cols: vec![
            (vec![5], vec![7]),
            (vec![0], vec![1]),
            (vec![3, -2], vec![1]),
            (vec![1], vec![1, 1]),
            (vec![0, 1], vec![2, 3]),
            (vec![-1, 0, 1], vec![-1, 1]),
            (vec![1, 2, 3, 4, 5, 6, 7], vec![9, 0, 0, 1]),
        ],
    };
    let (b, coeffs) = reconstruct_and_check(&toy, 12);
    assert!(univariate_box(&b.p_mons));
    let np = b.p_mons.len();
    let nl = b.l_mons.len();
    // the zero column has a zero numerator box
    assert!(coeffs[nl + np..nl + 2 * np].iter().all(Rational::is_zero));
}

#[test]
fn bivariate_row_is_reconstructed_exactly_through_the_row_reduction() {
    let toy = Bivariate {
        cols: vec![
            (
                vec![((0, 0), 3), ((1, 0), 1), ((0, 1), 2)],
                vec![((0, 0), 1), ((1, 1), 1)],
            ),
            (vec![((2, 0), 5), ((0, 0), -7)], vec![((0, 0), 1)]),
            (vec![((0, 1), 1)], vec![((0, 0), 2), ((1, 0), 3)]),
        ],
    };
    let (b, _) = reconstruct_and_check(&toy, 13);
    assert!(!univariate_box(&b.p_mons));
}

#[test]
fn thiele_degrees_are_those_of_the_reduced_function() {
    // (x^2 - 1)/(x - 1) = x + 1; (x^3 + 2)/(x^2 + 5x + 1); 0; 5/7
    let toy = Univariate {
        cols: vec![
            (vec![-1, 0, 1], vec![-1, 1]),
            (vec![2, 0, 0, 1], vec![1, 5, 1]),
            (vec![0], vec![1]),
            (vec![5], vec![7]),
        ],
    };
    let f = field(4);
    let info = probe_degrees(&toy, &f, 3, 1, 4000).unwrap();
    assert_eq!(info.total, vec![(1, 0), (3, 2), (0, 0), (0, 0)]);
    assert_eq!(info.per_var, vec![info.total.clone()]);
}
