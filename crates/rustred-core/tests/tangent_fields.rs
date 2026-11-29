//! Tangent vector fields of massless propagator sectors.
//!
//! - the dimension of the field space against an independent count: the
//!   vanishing of `V(x_j)` on `x_j = 0` at random points instead of the
//!   monomial coefficients;
//! - invalid input is refused;
//! - ignored: the dimensions of the five-loop propagator families of the
//!   prototype's field generator (T266 and T282; nullity / action rank), and
//!   the product quotient of the 14-line T266 top.
//!
//! ```text
//! cargo test --release -p rustred --test tangent_fields -- --ignored --nocapture
//! ```
mod support;

use std::sync::Arc;

use rustred::family::IntegralFamily;
use rustred::solver::SolverError;
use rustred::solver::tangent_sweep::{SweepPoint, TangentFields, TangentOptions};

use support::p_integrals::{BE, KITE, LA, LADDER_4L, NO, PFamily, compile};

const PRIME: u64 = (1 << 61) - 1;

/// The fourteen lines and six numerators of the five-loop propagator family
/// T266 in one presentation (`k1 .. k5, q`).
const T266: [[i64; 6]; 20] = [
    [-1, -1, 0, 1, 1, -1],
    [1, 1, 0, 0, 0, 0],
    [0, 0, 0, -1, -1, 1],
    [0, 0, 0, 0, -1, 0],
    [0, 0, 0, -1, 0, 0],
    [0, 0, 0, 1, 1, 0],
    [0, 0, -1, 0, 0, 0],
    [0, -1, 0, 0, 0, 0],
    [0, 1, 1, 0, 0, 0],
    [-1, 0, 0, 0, 1, 0],
    [1, 1, 1, 0, -1, 1],
    [0, -1, -1, 0, 0, -1],
    [-1, 0, 0, 0, 0, 0],
    [0, 0, -1, -1, 0, 0],
    [1, 0, 0, 0, 0, 1],
    [0, 1, 0, 0, 0, 1],
    [0, 0, 0, 1, 0, 1],
    [1, 0, -1, 0, 0, 0],
    [1, 0, 0, -1, 0, 0],
    [0, 1, 0, -1, 0, 0],
];

/// The five-loop family T282 in the presentation of the reduction package.
const T282: [[i64; 6]; 20] = [
    [0, 0, -1, 0, 0, 0],
    [0, 0, 0, 0, -1, 0],
    [0, 0, 0, -1, 0, 0],
    [1, -1, -1, 1, -1, 1],
    [0, -1, -1, 1, 0, 1],
    [0, 1, 1, -1, 1, -1],
    [-1, 0, 1, -1, 1, -1],
    [1, 0, -1, 1, 0, 1],
    [0, 1, 1, 0, 0, 0],
    [1, 0, 0, 0, 0, 1],
    [0, -1, -1, 0, 0, 1],
    [-1, 0, 0, 0, 0, 0],
    [0, -1, 0, 0, 0, 0],
    [-1, 0, 1, 0, 0, -1],
    [1, -1, 0, 0, 0, 0],
    [1, 0, -1, 0, 0, 0],
    [1, 0, 0, -1, 0, 0],
    [0, 0, 0, -1, 0, 1],
    [0, 0, 0, 0, -1, 1],
    [0, 0, 1, 0, -1, 0],
];

fn five_loop_family(rows: &[[i64; 6]; 20], name: &str) -> Arc<IntegralFamily> {
    let names = ["k1", "k2", "k3", "k4", "k5", "q"];
    let props: String = rows
        .iter()
        .enumerate()
        .map(|(slot, row)| {
            let momentum: String = row
                .iter()
                .zip(names)
                .filter(|(c, _)| **c != 0)
                .map(|(c, name)| format!("{c:+}*{name}"))
                .collect();
            format!("  prop(D{},({momentum})^2,1),\n", slot + 1)
        })
        .collect();
    let source = format!(
        "I(\n  name({name}),\n  loops(k1,k2,k3,k4,k5),\n  externals(q),\n  dimension(d),\n{props}  gram(q,q,1)\n)"
    );
    Arc::new(compile(&source))
}

fn point(family: &IntegralFamily) -> SweepPoint {
    SweepPoint::new(family, PRIME, &[("d", 1_685_832_758_911_667_695)]).unwrap()
}

fn fields(
    family: &IntegralFamily,
    lines: &[usize],
    degree: usize,
    workers: usize,
) -> TangentFields {
    let options = TangentOptions { degree, workers };
    TangentFields::generate(family, &point(family), lines, &options).unwrap()
}

fn mul(a: u64, b: u64) -> u64 {
    (u128::from(a) * u128::from(b) % u128::from(PRIME)) as u64
}

fn power(mut base: u64, mut exponent: u64) -> u64 {
    let mut result = 1;
    while exponent > 0 {
        if exponent & 1 == 1 {
            result = mul(result, base);
        }
        base = mul(base, base);
        exponent >>= 1;
    }
    result
}

/// Rank of a dense matrix modulo the prime.
fn rank(mut rows: Vec<Vec<u64>>) -> usize {
    let mut rank = 0;
    let columns = rows.first().map_or(0, Vec::len);
    for column in 0..columns {
        let Some(pivot) = (rank..rows.len()).find(|&r| rows[r][column] != 0) else {
            continue;
        };
        rows.swap(rank, pivot);
        let inverse = power(rows[rank][column], PRIME - 2);
        let pivot_row: Vec<u64> = rows[rank].iter().map(|&v| mul(v, inverse)).collect();
        for row in rows.iter_mut().skip(rank + 1) {
            if row[column] != 0 {
                let factor = row[column];
                for (value, pivot_value) in row.iter_mut().zip(&pivot_row) {
                    *value = (*value + PRIME - mul(factor, *pivot_value)) % PRIME;
                }
            }
        }
        rank += 1;
    }
    rank
}

/// The dimension of the tangent fields by evaluation at points with
/// `x_j = 0`: `V(x_j)` must vanish there. The derivative forms come from the
/// momenta directly: with `x_c = l_c^2` and `l_c` linear in the momenta,
/// `v . d x_c / d k_i = 2 c_i v . l_c`, written in the coordinates by solving
/// for the scalar products.
fn independent_dimension(family: &PFamily, lines: &[usize], degree: usize) -> usize {
    let momenta = family.loops + 1;
    let coordinates = family.lines.len() + 1;
    // Scalar products: all pairs of loops, loop-q, and q.q = x_N.
    let pairs: Vec<(usize, usize)> = (0..momenta)
        .flat_map(|a| (a..momenta).map(move |b| (a, b)))
        .collect();
    let index = |a: usize, b: usize| pairs.iter().position(|&p| p == (a.min(b), a.max(b)));
    let square = |row: &[i64]| -> Vec<u64> {
        pairs
            .iter()
            .map(|&(a, b)| {
                let c = row[a] * row[b] * if a == b { 1 } else { 2 };
                (c.rem_euclid(PRIME as i64)) as u64
            })
            .collect()
    };
    // Rows: coordinates in scalar products; the last is q.q.
    let mut system: Vec<Vec<u64>> = family
        .lines
        .iter()
        .map(|row| {
            let mut row = row.to_vec();
            row.resize(momenta, 0);
            square(&row)
        })
        .collect();
    let mut q = vec![0i64; momenta];
    q[family.loops] = 1;
    system.push(square(&q));
    // Invert: scalar product -> coordinates (coordinates = unknowns).
    let n = system.len();
    assert_eq!(n, pairs.len());
    let mut inverse: Vec<Vec<u64>> = (0..n)
        .map(|r| {
            let mut row = system[r].clone();
            row.extend((0..n).map(|c| u64::from(c == r)));
            row
        })
        .collect();
    for column in 0..n {
        let pivot = (column..n).find(|&r| inverse[r][column] != 0).unwrap();
        inverse.swap(column, pivot);
        let factor = power(inverse[column][column], PRIME - 2);
        for value in &mut inverse[column] {
            *value = mul(*value, factor);
        }
        let pivot_row = inverse[column].clone();
        for (r, row) in inverse.iter_mut().enumerate() {
            if r != column && row[column] != 0 {
                let factor = row[column];
                for (value, p) in row.iter_mut().zip(&pivot_row) {
                    *value = (*value + PRIME - mul(factor, *p)) % PRIME;
                }
            }
        }
    }
    // sp_s = sum_c inverse[s][n + c] x_c.
    let derivative = |line: &[i64], i: usize, v: usize| -> Vec<u64> {
        // 2 l_i (v . l) as a form in the coordinates.
        let mut sp = vec![0u64; n];
        for (b, &c) in line.iter().enumerate() {
            let slot = index(v, b).unwrap();
            let c = (2 * line[i] * c).rem_euclid(PRIME as i64) as u64;
            sp[slot] = (sp[slot] + c) % PRIME;
        }
        (0..n)
            .map(|c| {
                sp.iter().enumerate().fold(0, |sum, (s, &value)| {
                    (sum + mul(value, inverse[s][n + c])) % PRIME
                })
            })
            .collect()
    };
    let line_rows: Vec<Vec<i64>> = family
        .lines
        .iter()
        .map(|row| {
            let mut row = row.to_vec();
            row.resize(momenta, 0);
            row
        })
        .collect();
    // Monomials of the degree in the coordinates.
    fn monomials(variables: usize, degree: usize) -> Vec<Vec<usize>> {
        if variables == 0 {
            return if degree == 0 { vec![vec![]] } else { vec![] };
        }
        (0..=degree)
            .flat_map(|e| {
                monomials(variables - 1, degree - e)
                    .into_iter()
                    .map(move |mut rest| {
                        rest.insert(0, e);
                        rest
                    })
            })
            .collect()
    }
    let monomials = monomials(coordinates, degree);
    let unknowns = monomials.len() * family.loops * momenta;
    let mut rows = Vec::new();
    let mut state = 88_172_645_463_325_252u64;
    let mut random = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % PRIME
    };
    for &line in lines {
        for _ in 0..unknowns / 2 + 40 {
            let point: Vec<u64> = (0..coordinates)
                .map(|c| if c == line { 0 } else { random() })
                .collect();
            let mut row = Vec::with_capacity(unknowns);
            for monomial in &monomials {
                let value = monomial
                    .iter()
                    .zip(&point)
                    .fold(1, |value, (&e, &x)| mul(value, power(x, e as u64)));
                for i in 0..family.loops {
                    for v in 0..momenta {
                        let form = derivative(&line_rows[line], i, v);
                        let derivative = form
                            .iter()
                            .zip(&point)
                            .fold(0, |sum, (&c, &x)| (sum + mul(c, x)) % PRIME);
                        row.push(mul(value, derivative));
                    }
                }
            }
            rows.push(row);
        }
    }
    unknowns - rank(rows)
}

#[test]
fn field_dimensions_equal_an_independent_evaluation() {
    // Two loops: all degrees up to three of the five-line kite.
    let kite = KITE.family();
    let lines: Vec<usize> = (0..5).collect();
    for degree in 1..=3 {
        let expected = independent_dimension(&KITE, &lines, degree);
        assert_eq!(fields(&kite, &lines, degree, 1).nullity(), expected);
    }
    // A subsector of the three-loop family.
    let la = LA.family();
    for lines in [vec![0, 1, 2, 3, 4, 5, 6], vec![0, 2, 3, 4, 6]] {
        let expected = independent_dimension(&LA, &lines, 1);
        assert_eq!(fields(&la, &lines, 1, 2).nullity(), expected, "{lines:?}");
    }
}

#[test]
fn the_fields_act_independently_and_are_tangent() {
    let family = KITE.family();
    let lines: Vec<usize> = (0..5).collect();
    let one = fields(&family, &lines, 2, 1);
    assert!(one.action_rank() <= one.nullity());
    assert!(one.action_rank() > 0);
    assert_eq!(one.lines(), lines);
    assert_eq!(one.degree(), 2);
    // The result does not depend on the number of workers.
    let two = fields(&family, &lines, 2, 3);
    assert_eq!(one.component_sizes(), two.component_sizes());
    assert_eq!(one.action_rank(), two.action_rank());
    // A point with another prime sees the same space.
    let prime = 2_305_843_009_213_693_921u64;
    let other = SweepPoint::new(&family, prime, &[("d", 5)]).unwrap();
    let moved = TangentFields::generate(
        &family,
        &other,
        &lines,
        &TangentOptions {
            degree: 2,
            workers: 1,
        },
    )
    .unwrap();
    assert_eq!(moved.action_rank(), one.action_rank());
    assert_eq!(moved.nullity(), one.nullity());
}

#[test]
fn invalid_requests_are_errors() {
    let family = KITE.family();
    let good = point(&family);
    let options = TangentOptions {
        degree: 2,
        workers: 1,
    };
    let generate = |lines: &[usize], options: &TangentOptions| {
        TangentFields::generate(&family, &good, lines, options)
    };
    for (lines, options) in [
        (vec![], options),
        (vec![0, 0], options),
        (vec![7], options),
        (
            vec![0],
            TangentOptions {
                degree: 0,
                workers: 1,
            },
        ),
        (
            vec![0],
            TangentOptions {
                degree: 2,
                workers: 0,
            },
        ),
    ] {
        assert!(matches!(
            generate(&lines, &options),
            Err(SolverError::InvalidInput(_))
        ));
    }
    let bad = |prime, values: &[(&str, u64)]| SweepPoint::new(&family, prime, values).is_err();
    assert!(bad(PRIME, &[]));
    assert!(bad(PRIME, &[("d", 1), ("d", 2)]));
    assert!(bad(PRIME, &[("x", 1)]));
    assert!(bad(PRIME, &[("d", PRIME)]));
    assert!(bad(15, &[("d", 1)]));
    let other = KITE.family();
    let _ = other;
    // The quotient needs children of the right sector and degree.
    let top = fields(&family, &[0, 1, 2, 3, 4], 2, 1);
    let child = fields(&family, &[0, 1, 2, 3], 1, 1);
    assert!(
        top.quotient_by_products(&family, &good, &[(4, &child)])
            .is_ok()
    );
    assert!(
        top.quotient_by_products(&family, &good, &[(3, &child)])
            .is_err()
    );
}

/// One group of sectors (lines of the 14-line top without `pins`).
fn counts(family: &IntegralFamily, pins: &[usize], degree: usize) -> (usize, usize) {
    let lines: Vec<usize> = (0..14).filter(|l| !pins.contains(l)).collect();
    let started = std::time::Instant::now();
    let fields = fields(family, &lines, degree, 8);
    println!(
        "minus {pins:?} degree {degree}: {} unknowns, {} constraints, nullity {}, action rank {}, {:.1} s",
        fields.unknowns(),
        fields.constraints(),
        fields.nullity(),
        fields.action_rank(),
        started.elapsed().as_secs_f64()
    );
    (fields.nullity(), fields.action_rank())
}

#[test]
#[ignore = "long: the five-loop sectors of the prototype's field generator"]
fn five_loop_field_dimensions_equal_the_prototype() {
    let t266 = five_loop_family(&T266, "p266");
    for (pins, degree, expected) in [
        (vec![7], 2, (33, 13)),
        (vec![5], 2, (33, 13)),
        (vec![5, 7], 2, (60, 40)),
        (vec![5, 8], 2, (102, 82)),
        (vec![7, 8], 2, (154, 134)),
        (vec![3, 5], 2, (154, 134)),
        (vec![5, 7, 8], 2, (235, 215)),
        (vec![3, 5, 7, 8], 2, (426, 406)),
        (vec![3, 5, 7, 8, 13], 2, (557, 537)),
    ] {
        assert_eq!(counts(&t266, &pins, degree), expected, "minus {pins:?}");
    }
    // Another top: the 11-line sector of T282 minus lines 5, 7 and 9.
    let t282 = five_loop_family(&T282, "p282");
    let (_, action) = counts(&t282, &[5, 7, 9], 2);
    assert_eq!(action, 185, "T282 minus 5, 7, 9");
}

#[test]
#[ignore = "long: the degree-three fields of the 14-line top (minutes)"]
fn the_top_fields_and_their_product_quotient_equal_the_prototype() {
    let family = five_loop_family(&T266, "p266");
    let (nullity, action) = counts(&family, &[], 3);
    assert_eq!((nullity, action), (688, 283));
    let top = fields(&family, &(0..14).collect::<Vec<_>>(), 3, 8);
    let children: Vec<(usize, TangentFields)> = (0..14)
        .map(|line| {
            let lines: Vec<usize> = (0..14).filter(|&l| l != line).collect();
            (line, fields(&family, &lines, 2, 8))
        })
        .collect();
    let references: Vec<(usize, &TangentFields)> = children
        .iter()
        .map(|(line, fields)| (*line, fields))
        .collect();
    let quotient = top
        .quotient_by_products(&family, &point(&family), &references)
        .unwrap();
    println!(
        "products span {}, {} fields of the quotient",
        quotient.products,
        quotient.representatives.len()
    );
    assert_eq!(quotient.products, 174);
    assert_eq!(quotient.representatives.len(), 283 - 174);
}

// Families referenced only for the support module's use in other tests.
#[allow(dead_code)]
fn _all(_: &[&PFamily]) {}
#[allow(dead_code)]
fn _unused() {
    _all(&[&BE, &NO, &LADDER_4L]);
}
