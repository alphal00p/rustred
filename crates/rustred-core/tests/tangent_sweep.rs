//! The local solve of one sector with tangent-field relations.
//!
//! - on two- and three-loop massless propagator families the reduction
//!   `demand = local masters + pushes` is checked against the sector-box
//!   engine: both sides are reduced to the engine's masters modulo a prime and
//!   must be the same vector;
//! - ignored: the five-loop sectors of the prototype, with the demand files
//!   and results of its cascade (environment variable
//!   `TANGENT_ORACLE_CASCADE`, a directory of cascades, each with
//!   `dem_<sector>.txt` and `res_<sector>.txt`): the numbers of free columns per level and, after
//!   rewriting the prototype's free columns in this solver's, the coefficients
//!   of the local masters.
//!
//! ```text
//! TANGENT_ORACLE_CASCADE=<dir> TANGENT_ORACLE_ONLY=no5,no7 cargo test --release -p rustred --test tangent_sweep -- --ignored --nocapture
//! ```
mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use rustred::family::IntegralFamily;
use rustred::sector::CutConstraint;
use rustred::solver::SolverError;
use rustred::solver::sector_box::{
    BoxLaportaSession, BoxOptions, ExplicitSample, IdentityRouter, Seeding,
};
use rustred::solver::tangent_sweep::{
    BoxRules, LearnOptions, LearnedSector, SectorBox, SweepPoint, TangentFields, TangentOptions,
    WeightedIntegral,
};
use symbolica::domains::rational::Rational;

use support::p_integrals::{BE, KITE, LA, NO, PFamily, compile};

const PRIME: u64 = (1 << 61) - 1;
/// The dimension of the engine comparisons, as `(numerator, denominator)`.
const D: (u64, u64) = (37, 11);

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

fn d_value() -> u64 {
    mul(D.0, power(D.1, PRIME - 2))
}

fn point(family: &IntegralFamily) -> SweepPoint {
    SweepPoint::new(family, PRIME, &[("d", d_value())]).unwrap()
}

fn learn(
    family: &IntegralFamily,
    lines: &[usize],
    dotted: &[(usize, usize)],
    rank: usize,
    degree: usize,
) -> LearnedSector {
    let point = point(family);
    let fields = TangentFields::generate(
        family,
        &point,
        lines,
        &TangentOptions { degree, workers: 2 },
    )
    .unwrap();
    let bx = SectorBox::new(family.denominator_count(), lines, dotted, rank, None).unwrap();
    LearnedSector::learn(&fields, &point, &bx, &[], &LearnOptions::default()).unwrap()
}

/// Reduce every integral with the engine; `values[integral][master]`.
fn engine<const N: usize>(
    family: Arc<IntegralFamily>,
    integrals: &[[i16; N]],
) -> (Vec<[i16; N]>, BTreeMap<[i16; N], Vec<u64>>) {
    let options = BoxOptions {
        seeding: Seeding::Demand {
            extra_r: 0,
            extra_s: 0,
            max_growth: 2,
        },
        workers: 2,
        ..BoxOptions::default()
    };
    let router = IdentityRouter::shared(&family).unwrap();
    let mut session = BoxLaportaSession::<N>::new(
        family.clone(),
        &CutConstraint::none(N).unwrap(),
        router,
        options,
    )
    .unwrap();
    session.extend(integrals, &[]).unwrap();
    let table = session
        .probe_explicit(
            integrals,
            &ExplicitSample {
                prime: PRIME,
                point: vec![("d".to_string(), Rational::from((D.0 as i64, D.1 as i64)))],
            },
        )
        .unwrap();
    let values = table
        .targets
        .iter()
        .zip(&table.values)
        .map(|(target, row)| (*target, row.clone()))
        .collect();
    (table.masters.clone(), values)
}

/// Deterministic pseudo-random numbers.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// A random demand on the box, of numerator degree at most `rank`.
fn random_demand(
    sector: &LearnedSector,
    rank: usize,
    states: usize,
    terms: usize,
    random: &mut Random,
) -> Vec<WeightedIntegral> {
    let bx = sector.sector();
    let mut demand = Vec::new();
    for _ in 0..terms {
        let state = (random.next() as usize) % states;
        let mut powers: Vec<i16> = vec![0; bx.slots()];
        for &line in bx.lines() {
            powers[line] = 1;
        }
        let dots = bx.dotted().len();
        let picks = random.next() as usize;
        if dots > 0 {
            let line = bx.dotted()[picks % dots];
            powers[line] += (state % 2) as i16;
        }
        let mut left = random.next() as usize % (rank + 1);
        while left > 0 {
            let numerators = bx.numerators();
            if numerators.is_empty() {
                break;
            }
            powers[numerators[random.next() as usize % numerators.len()]] -= 1;
            left -= 1;
        }
        demand.push((powers, random.next() % PRIME));
    }
    demand
}

fn weighted<const N: usize>(
    terms: &[WeightedIntegral],
    values: &BTreeMap<[i16; N], Vec<u64>>,
    masters: usize,
) -> Vec<u64> {
    let mut total = vec![0u64; masters];
    for (powers, coefficient) in terms {
        let key: [i16; N] = powers.as_slice().try_into().unwrap();
        for (entry, value) in total.iter_mut().zip(&values[&key]) {
            *entry = (*entry + mul(*coefficient, *value)) % PRIME;
        }
    }
    total
}

/// The demand, its masters and its pushes give the same vector on the
/// engine's masters.
fn check_against_engine<const N: usize>(
    family: &PFamily,
    lines: &[usize],
    dotted: &[(usize, usize)],
    rank: usize,
    demand_rank: usize,
    degree: usize,
) -> (usize, usize) {
    let native = family.family();
    let sector = learn(&native, lines, dotted, rank, degree);
    let mut random = Random(0x9E37_79B9);
    let demand = random_demand(
        &sector,
        demand_rank,
        sector.sector().state_count(),
        6,
        &mut random,
    );
    let reduction = sector.reduce(&demand).unwrap();
    let mut all: Vec<[i16; N]> = demand
        .iter()
        .chain(&reduction.masters)
        .chain(&reduction.pushes)
        .map(|(powers, _)| powers.as_slice().try_into().unwrap())
        .collect();
    all.sort_unstable();
    all.dedup();
    let (masters, values) = engine(native.clone(), &all);
    let left = weighted(&demand, &values, masters.len());
    let sum = |masters_part: &[WeightedIntegral], pushes_part: &[WeightedIntegral]| {
        let mut right = weighted(masters_part, &values, masters.len());
        for (entry, value) in right
            .iter_mut()
            .zip(weighted(pushes_part, &values, masters.len()))
        {
            *entry = (*entry + value) % PRIME;
        }
        right
    };
    assert_eq!(
        left,
        sum(&reduction.masters, &reduction.pushes),
        "{}: lines {lines:?} rank {rank} dots {dotted:?}",
        family.name
    );
    // Negative controls: every changed coefficient whose integral the engine
    // does not reduce to zero must be noticed.
    let mut changed = 0;
    for position in 0..reduction.masters.len() + reduction.pushes.len() {
        let mut masters_part = reduction.masters.clone();
        let mut pushes_part = reduction.pushes.clone();
        let entry = match position.checked_sub(masters_part.len()) {
            None => &mut masters_part[position],
            Some(push) => &mut pushes_part[push],
        };
        let key: [i16; N] = entry.0.as_slice().try_into().unwrap();
        if values[&key].iter().all(|&value| value == 0) {
            continue;
        }
        entry.1 = (entry.1 + 1) % PRIME;
        assert_ne!(left, sum(&masters_part, &pushes_part));
        changed += 1;
    }
    assert!(
        changed > 0,
        "{}: no effective negative control",
        family.name
    );
    assert!(!left.iter().all(|&value| value == 0));
    (reduction.masters.len(), reduction.pushes.len())
}

#[test]
fn a_three_loop_sector_reduces_like_the_engine() {
    // The nine-slot families: eight lines and one numerator. The seven-line
    // sectors have two numerators.
    let (masters, pushes) =
        check_against_engine::<9>(&LA, &[0, 1, 2, 3, 4, 5, 7], &[(0, 2)], 3, 2, 2);
    assert!(pushes > 0);
    let _ = masters;
    check_against_engine::<9>(&NO, &[0, 1, 2, 3, 4, 5, 6], &[(1, 2)], 3, 2, 2);
    check_against_engine::<9>(&BE, &[0, 1, 2, 3, 4, 6, 7], &[(2, 2)], 3, 2, 2);
}

#[test]
fn dotted_lines_and_higher_degree_fields_agree_as_well() {
    check_against_engine::<9>(&LA, &[0, 1, 2, 3, 4, 5, 7], &[(0, 2), (3, 2)], 2, 1, 2);
    // The kite without its fifth line: the numerator is the missing line.
    let (_, pushes) = check_against_engine::<5>(&KITE, &[0, 1, 2, 3], &[(0, 2)], 4, 2, 2);
    assert!(pushes > 0);
}

#[test]
fn invalid_demands_and_boxes_are_errors() {
    let family = LA.family();
    let sector = learn(&family, &[0, 1, 2, 3, 4, 5, 7], &[(0, 2)], 3, 2);
    let mut powers = vec![1i16, 1, 1, 1, 1, 1, 0, 1, 0];
    assert!(sector.reduce(&[(powers.clone(), 5)]).is_ok());
    powers[2] = 2;
    assert!(matches!(
        sector.reduce(&[(powers.clone(), 5)]),
        Err(SolverError::InvalidInput(_))
    ));
    powers[2] = 1;
    powers[6] = -9;
    assert!(sector.reduce(&[(powers.clone(), 5)]).is_err());
    assert!(sector.reduce(&[(vec![1, 1], 5)]).is_err());
    // A demand of another sector is passed on unchanged.
    let other = vec![1i16, 1, 1, 1, 1, 0, 0, 1, 0];
    let pass = sector.reduce(&[(other.clone(), 5)]).unwrap();
    assert!(pass.masters.is_empty());
    assert_eq!(pass.pushes, vec![(other, 5)]);
    // Fields of another sector or a box smaller than the degree.
    let point = point(&family);
    let options = TangentOptions {
        degree: 2,
        workers: 1,
    };
    let fields =
        TangentFields::generate(&family, &point, &[0, 1, 2, 3, 4, 5, 7], &options).unwrap();
    let small = SectorBox::new(9, &[0, 1, 2, 3, 4, 5, 7], &[(0, 2)], 1, None).unwrap();
    let other = SectorBox::new(9, &[0, 1, 2, 3, 4, 5, 6], &[(0, 2)], 3, None).unwrap();
    for bx in [&small, &other] {
        assert!(LearnedSector::learn(&fields, &point, bx, &[], &LearnOptions::default()).is_err());
    }
    assert!(
        LearnedSector::learn(
            &fields,
            &point,
            &SectorBox::new(9, &[0, 1, 2, 3, 4, 5, 7], &[(0, 2)], 3, None).unwrap(),
            &[8],
            &LearnOptions::default()
        )
        .is_err()
    );
    // A point of another prime.
    let other_point = SweepPoint::new(&family, 2_305_843_009_213_693_921, &[("d", 7)]).unwrap();
    assert!(
        LearnedSector::learn(
            &fields,
            &other_point,
            &SectorBox::new(9, &[0, 1, 2, 3, 4, 5, 7], &[(0, 2)], 3, None).unwrap(),
            &[],
            &LearnOptions::default()
        )
        .is_err()
    );
}

#[test]
fn the_free_columns_depend_on_the_order_of_columns_only() {
    let family = LA.family();
    let lines = [0, 1, 2, 3, 4, 5, 7];
    let point = point(&family);
    let fields = TangentFields::generate(
        &family,
        &point,
        &lines,
        &TangentOptions {
            degree: 2,
            workers: 2,
        },
    )
    .unwrap();
    let bx = SectorBox::new(9, &lines, &[(0, 2)], 3, None).unwrap();
    let mut reference: Option<Vec<Vec<i16>>> = None;
    for (peel, seed, workers) in [
        (Some(true), 1, 1),
        (Some(false), 1, 1),
        (Some(true), 99, 2),
        (Some(false), 99, 3),
        (None, 5, 2),
    ] {
        let sector = LearnedSector::learn(
            &fields,
            &point,
            &bx,
            &[],
            &LearnOptions {
                peel,
                workers,
                seed,
            },
        )
        .unwrap();
        let free = sector.free_columns().to_vec();
        assert!(free.len() <= sector.report().columns);
        match &reference {
            None => reference = Some(free),
            Some(expected) => assert_eq!(&free, expected, "peel {peel:?} seed {seed}"),
        }
    }
}

// ---------------------------------------------------------------- oracle

/// Canonical masters of a solution by rewriting the demand
/// `sum_j c_j free_j` (the prototype's free columns) in this sector's: the
/// prototype's result is re-reduced.
fn combine(sector: &LearnedSector, terms: &[WeightedIntegral]) -> BTreeMap<Vec<i16>, u64> {
    let mut out = BTreeMap::new();
    for (powers, value) in sector.reduce(terms).unwrap().masters {
        out.insert(powers, value);
    }
    out
}

/// `rhs [X|M] powers coefficient` lines of a demand or result file.
fn read_lines(
    path: &std::path::Path,
    kind: Option<char>,
) -> BTreeMap<usize, Vec<WeightedIntegral>> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|_| panic!("cannot read {path:?}"));
    let mut out: BTreeMap<usize, Vec<WeightedIntegral>> = BTreeMap::new();
    for line in text.lines() {
        let mut fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 22 {
            continue;
        }
        let rhs: usize = fields.remove(0).parse().unwrap();
        if matches!(fields[0], "X" | "M") {
            let found = fields.remove(0).chars().next().unwrap();
            if kind.is_some() && kind != Some(found) {
                continue;
            }
        } else if kind.is_some() {
            continue;
        }
        let powers: Vec<i16> = fields[..20].iter().map(|s| s.parse().unwrap()).collect();
        let value: u64 = fields[20].parse().unwrap();
        out.entry(rhs).or_default().push((powers, value));
    }
    out
}

const T282_ROWS: [[i64; 6]; 20] = [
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

/// The five-loop propagator families of `tangent_fields.rs`, by source.
fn five_loop(name: &str, rows: &[[i64; 6]; 20]) -> Arc<IntegralFamily> {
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

fn t266() -> Arc<IntegralFamily> {
    const ROWS: [[i64; 6]; 20] = [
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
    five_loop("p266", &ROWS)
}

struct Case {
    /// Subdirectory of the oracle directory with the demand and result files.
    dir: &'static str,
    name: &'static str,
    pins: &'static [usize],
    degree: usize,
    /// Free columns per `(numerator degree, dot state)` of the prototype.
    free: &'static [((usize, usize), usize)],
}

/// The prototype's cascade on the cut of the eleven lines without 5, 7 and
/// 8: box of rank 8, line 10 dotted up to power 3, one value of `d`.
const CASES: &[Case] = &[
    Case {
        dir: "c11d0",
        name: "top",
        pins: &[],
        degree: 3,
        free: &[
            ((0, 0), 1),
            ((0, 1), 1),
            ((0, 2), 1),
            ((1, 0), 5),
            ((1, 2), 3),
            ((8, 0), 6),
            ((8, 1), 6),
            ((8, 2), 6),
        ],
    },
    Case {
        dir: "c11d0",
        name: "no5",
        pins: &[5],
        degree: 2,
        free: &[
            ((0, 0), 1),
            ((0, 2), 1),
            ((1, 0), 1),
            ((1, 2), 1),
            ((8, 0), 8),
            ((8, 1), 8),
            ((8, 2), 8),
        ],
    },
    Case {
        dir: "c11d0",
        name: "no7",
        pins: &[7],
        degree: 2,
        free: &[
            ((0, 0), 1),
            ((0, 1), 1),
            ((7, 0), 2),
            ((7, 1), 2),
            ((7, 2), 3),
            ((8, 0), 8),
            ((8, 1), 8),
            ((8, 2), 8),
        ],
    },
    Case {
        dir: "c11d0",
        name: "no8",
        pins: &[8],
        degree: 2,
        free: &[
            ((0, 0), 1),
            ((0, 1), 1),
            ((0, 2), 1),
            ((1, 2), 2),
            ((8, 0), 8),
            ((8, 1), 8),
            ((8, 2), 8),
        ],
    },
    Case {
        dir: "c11d0",
        name: "no5_8",
        pins: &[5, 8],
        degree: 2,
        free: &[((0, 0), 1), ((8, 0), 3), ((8, 1), 3), ((8, 2), 3)],
    },
    Case {
        dir: "c11d0",
        name: "no7_8",
        pins: &[7, 8],
        degree: 2,
        free: &[((8, 0), 3), ((8, 1), 3), ((8, 2), 3)],
    },
    Case {
        dir: "c11d0",
        name: "no5_7_8",
        pins: &[5, 7, 8],
        degree: 2,
        free: &[((8, 0), 1), ((8, 1), 1), ((8, 2), 1)],
    },
    // Without a triangle: the solve of the prototype's first version took
    // 494 s (dense); its free columns: eight at degree 8 in every dot state.
    Case {
        dir: "c11d0",
        name: "no5_7",
        pins: &[5, 7],
        degree: 2,
        free: &[((8, 0), 8), ((8, 1), 8), ((8, 2), 8)],
    },
    Case {
        dir: "c9d0",
        name: "no7_8_13",
        pins: &[7, 8, 13],
        degree: 2,
        free: &[],
    },
    Case {
        dir: "c9d0",
        name: "no5_7_8_13",
        pins: &[5, 7, 8, 13],
        degree: 2,
        free: &[],
    },
    Case {
        dir: "c10d0",
        name: "no3_5_7_8",
        pins: &[3, 5, 7, 8],
        degree: 2,
        free: &[],
    },
    Case {
        dir: "c9d0",
        name: "no3_5_7_8_13",
        pins: &[3, 5, 7, 8, 13],
        degree: 2,
        free: &[((0, 0), 1)],
    },
];

fn run_cascade_case(
    case: &Case,
    rank: usize,
    dir: Option<&std::path::Path>,
) -> (usize, usize, usize) {
    let family = t266();
    let point = SweepPoint::new(&family, PRIME, &[("d", 1_685_832_758_911_667_695)]).unwrap();
    let lines: Vec<usize> = (0..14).filter(|l| !case.pins.contains(l)).collect();
    let started = std::time::Instant::now();
    let fields = TangentFields::generate(
        &family,
        &point,
        &lines,
        &TangentOptions {
            degree: case.degree,
            workers: 8,
        },
    )
    .unwrap();
    let fields_seconds = started.elapsed().as_secs_f64();
    let cut: Vec<usize> = lines.clone();
    let bx = SectorBox::new(20, &lines, &[(10, 3)], rank, None).unwrap();
    let started = std::time::Instant::now();
    let sector = LearnedSector::learn(
        &fields,
        &point,
        &bx,
        &cut,
        &LearnOptions {
            workers: 8,
            ..LearnOptions::default()
        },
    )
    .unwrap();
    let report = sector.report();
    println!(
        "{}: fields {:.1} s, learn {:.1} s, {} columns, {} relations, {} used rows, {} blocks, front {}, {} parameters, {} late, free by level {:?}",
        case.name,
        fields_seconds,
        started.elapsed().as_secs_f64(),
        report.columns,
        report.relations,
        report.used_rows,
        report.blocks,
        report.front,
        report.parameters,
        report.late,
        report.free_by_level
    );
    if rank == 8 {
        let expected: BTreeMap<(usize, usize), usize> = case.free.iter().copied().collect();
        assert_eq!(report.free_by_level, expected, "{}", case.name);
    }
    let Some(dir) = dir else {
        return (report.columns, report.free.len(), 0);
    };
    let dir = dir.join(case.dir);
    let demand = read_lines(&dir.join(format!("dem_{}.txt", case.name)), None);
    let result = read_lines(&dir.join(format!("res_{}.txt", case.name)), Some('M'));
    let mut compared = 0;
    for (rhs, terms) in &demand {
        let mine = sector.reduce(terms).unwrap();
        assert!(mine.pushes.is_empty(), "maximal cut");
        let mine: BTreeMap<Vec<i16>, u64> = mine.masters.into_iter().collect();
        let theirs = result.get(rhs).cloned().unwrap_or_default();
        // Rewrite the prototype's free columns in this solver's.
        let rewritten = combine(&sector, &theirs);
        assert_eq!(
            mine,
            rewritten,
            "{} rhs {rhs}: {} local masters, the prototype has {}",
            case.name,
            mine.len(),
            theirs.len()
        );
        compared += mine.len();
    }
    (report.columns, report.free.len(), compared)
}

/// All cases, or those named in `TANGENT_ORACLE_ONLY` (comma separated).
fn selected(case: &Case) -> bool {
    match std::env::var("TANGENT_ORACLE_ONLY") {
        Ok(names) => names.split(',').any(|name| name == case.name),
        Err(_) => true,
    }
}

fn oracle_directory() -> Option<std::path::PathBuf> {
    std::env::var_os("TANGENT_ORACLE_CASCADE").map(std::path::PathBuf::from)
}

#[test]
#[ignore = "long: local solves of T266 sectors against the prototype's results"]
fn the_cascade_sectors_reproduce_the_prototype() {
    let Some(dir) = oracle_directory() else {
        println!("TANGENT_ORACLE_CASCADE is not set: only the levels are compared");
        return;
    };
    for case in CASES.iter().filter(|case| selected(case)) {
        let (columns, free, compared) = run_cascade_case(case, 8, Some(&dir));
        println!(
            "{}: {columns} columns, {free} free, {compared} coefficients compared",
            case.name
        );
    }
}

/// The sector of T282 without the lines 5, 7 and 9, with two dotted lines
/// (line 0 up to power 3, line 8 up to power 2), numerators up to degree 8.
/// The prototype's solve leaves nine free columns at degree 8 in each of the
/// six dot states and nothing below it.
#[test]
#[ignore = "long: a local solve of a T282 sector"]
fn a_t282_sector_closes_like_the_prototype() {
    let family = five_loop("p282", &T282_ROWS);
    let point = SweepPoint::new(&family, PRIME, &[("d", 1_685_832_758_911_667_695)]).unwrap();
    let lines: Vec<usize> = (0..14).filter(|l| ![5, 7, 9].contains(l)).collect();
    let fields = TangentFields::generate(
        &family,
        &point,
        &lines,
        &TangentOptions {
            degree: 2,
            workers: 8,
        },
    )
    .unwrap();
    assert_eq!(fields.action_rank(), 185);
    let bx = SectorBox::new(20, &lines, &[(0, 3), (8, 2)], 8, None).unwrap();
    let started = std::time::Instant::now();
    let sector = LearnedSector::learn(
        &fields,
        &point,
        &bx,
        &lines,
        &LearnOptions {
            workers: 8,
            ..LearnOptions::default()
        },
    )
    .unwrap();
    let report = sector.report();
    println!(
        "T282 minus 5, 7, 9: {} columns, {} relations, {} used rows, {} free, {} late, {:.1} s",
        report.columns,
        report.relations,
        report.used_rows,
        report.free.len(),
        report.late,
        started.elapsed().as_secs_f64()
    );
    assert_eq!(report.columns, 145_860);
    let expected: BTreeMap<(usize, usize), usize> = (0..6).map(|s| ((8, s), 9)).collect();
    assert_eq!(report.free_by_level, expected);
}

#[test]
#[ignore = "long: one T266 sector per line count without oracle files"]
fn one_sector_per_line_count_closes_like_the_prototype() {
    for case in CASES.iter().filter(|case| case.degree == 2) {
        run_cascade_case(case, 8, None);
    }
}

/// Unused here: keeps the box rules visible in one place.
#[test]
fn box_rules_size_the_box() {
    let rules = BoxRules::measured();
    assert_eq!(rules.rank_margin(11), 1);
}
