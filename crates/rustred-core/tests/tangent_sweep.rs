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
    BoxRules, CertificateOptions, LearnOptions, LearnedSector, NullRows, RelationOptions,
    SectorBox, SectorReduction, SectorStructure, SweepCache, SweepCacheOptions, SweepFunction,
    SweepOptions, SweepPoint, SweepResult, TangentFields, TangentOptions, TerminalBasis,
    WeightedIntegral, certify, relations, sweep, sweep_points, value,
};
use symbolica::domains::rational::Rational;

use support::p_integrals::{BE, BUBBLE, KITE, LA, NO, PFamily, compile};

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

/// The masters of an engine run and, per integral, its coefficients on them.
type EngineTable<const N: usize> = (Vec<[i16; N]>, BTreeMap<[i16; N], Vec<u64>>);

/// Reduce every integral with the engine; `values[integral][master]`.
fn engine<const N: usize>(family: Arc<IntegralFamily>, integrals: &[[i16; N]]) -> EngineTable<N> {
    engine_with(
        family,
        integrals,
        Seeding::Demand {
            extra_r: 0,
            extra_s: 0,
            max_growth: 2,
        },
    )
}

/// As [`engine`] with a box that closes the whole family, so that its masters
/// are independent.
fn closed_engine<const N: usize>(
    family: Arc<IntegralFamily>,
    integrals: &[[i16; N]],
) -> EngineTable<N> {
    engine_with(family, integrals, Seeding::KiraBox { r: 16, s: 2, d: 2 })
}

fn engine_with<const N: usize>(
    family: Arc<IntegralFamily>,
    integrals: &[[i16; N]],
    seeding: Seeding,
) -> EngineTable<N> {
    let options = BoxOptions {
        seeding,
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

// ------------------------------------------------------- replay, certificate

/// Everything needed to solve one sector of a small family.
struct Sector {
    family: Arc<IntegralFamily>,
    lines: Vec<usize>,
    bx: SectorBox,
    degree: usize,
}

impl Sector {
    fn new(
        family: &PFamily,
        lines: &[usize],
        dotted: &[(usize, usize)],
        rank: usize,
        degree: usize,
    ) -> Self {
        let family = family.family();
        Self {
            bx: SectorBox::new(family.denominator_count(), lines, dotted, rank, None).unwrap(),
            lines: lines.to_vec(),
            degree,
            family,
        }
    }

    fn point(&self, prime: u64, d: u64) -> SweepPoint {
        SweepPoint::new(&self.family, prime, &[("d", d)]).unwrap()
    }

    fn fields(&self, point: &SweepPoint) -> TangentFields {
        TangentFields::generate(
            &self.family,
            point,
            &self.lines,
            &TangentOptions {
                degree: self.degree,
                workers: 2,
            },
        )
        .unwrap()
    }

    fn learn(&self, point: &SweepPoint, fields: &TangentFields) -> LearnedSector {
        LearnedSector::learn(fields, point, &self.bx, &[], &LearnOptions::default()).unwrap()
    }

    fn replay(
        &self,
        structure: &SectorStructure,
        point: &SweepPoint,
        fields: &TangentFields,
    ) -> Result<LearnedSector, SolverError> {
        LearnedSector::replay(
            structure,
            fields,
            point,
            &self.bx,
            &[],
            &LearnOptions {
                workers: 1,
                seed: 3,
                ..LearnOptions::default()
            },
            4_000,
        )
    }

    /// A demand, and its reduction with the multipliers.
    fn demand(
        &self,
        sector: &LearnedSector,
        terms: usize,
    ) -> (Vec<WeightedIntegral>, SectorReduction) {
        let mut random = Random(0x1234_5678);
        let demand = random_demand(sector, 2, sector.sector().state_count(), terms, &mut random);
        let reduction = sector.reduce_with(&demand, true).unwrap();
        (demand, reduction)
    }

    fn certify(
        &self,
        point: &SweepPoint,
        fields: &TangentFields,
        demand: &[WeightedIntegral],
        reduction: &SectorReduction,
    ) -> Result<(), SolverError> {
        certify(
            &self.family,
            point,
            fields,
            demand,
            reduction,
            &CertificateOptions {
                points: 3,
                ..CertificateOptions::default()
            },
        )
    }
}

fn three_loop_sectors() -> Vec<Sector> {
    vec![
        Sector::new(&LA, &[0, 1, 2, 3, 4, 5, 7], &[(0, 2)], 3, 2),
        Sector::new(&NO, &[0, 1, 2, 3, 4, 5, 6], &[(1, 2)], 3, 2),
        Sector::new(&BE, &[0, 1, 2, 3, 4, 6, 7], &[(2, 2)], 3, 2),
        Sector::new(&LA, &[0, 1, 2, 3, 4, 5, 7], &[(0, 2), (3, 2)], 2, 2),
    ]
}

const PRIME_2: u64 = 2_305_843_009_213_693_921;

/// Fields of one prime and a point of another: learn and replay refuse them as
/// invalid input before any arithmetic mixes the two fields. At `PRIME` the
/// Montgomery residue of `-1` is `PRIME - 8`, above `PRIME_2`, so negating it
/// modulo `PRIME_2` overflowed in a debug build before the check came first.
#[test]
fn fields_and_a_point_of_different_primes_are_refused() {
    let different = |result: Result<LearnedSector, SolverError>| match result {
        Err(SolverError::InvalidInput(message)) => message.contains("different primes"),
        _ => false,
    };
    let sector = Sector::new(&LA, &[0, 1, 2, 3, 4, 5, 7], &[(0, 2)], 3, 2);
    let point = sector.point(PRIME, d_value());
    let other_point = sector.point(PRIME_2, 7);
    let fields = sector.fields(&point);
    let other_fields = sector.fields(&other_point);
    let structure = sector.learn(&point, &fields).structure();
    for (fields, point) in [(&fields, &other_point), (&other_fields, &point)] {
        assert!(different(LearnedSector::learn(
            fields,
            point,
            &sector.bx,
            &[],
            &LearnOptions::default()
        )));
        assert!(different(LearnedSector::replay(
            &structure,
            fields,
            point,
            &sector.bx,
            &[],
            &LearnOptions::default(),
            10,
        )));
    }
}

#[test]
fn a_replay_equals_the_learn_at_its_point_and_holds_at_others() {
    for sector in three_loop_sectors() {
        let (d1, d2) = (d_value(), 1_234_567_890_123_456_789);
        let point = sector.point(PRIME, d1);
        let fields = sector.fields(&point);
        let learned = sector.learn(&point, &fields);
        let structure = learned.structure();
        // Through bytes: every field is read again.
        let bytes = structure.to_bytes().unwrap();
        assert_eq!(SectorStructure::from_bytes(&bytes).unwrap(), structure);
        // The same point: the same numbers, and the same structure again.
        let again = sector.replay(&structure, &point, &fields).unwrap();
        assert_eq!(again.structure(), structure);
        assert_eq!(again.free_columns(), learned.free_columns());
        let (demand, reduction) = sector.demand(&learned, 5);
        assert_eq!(again.reduce_with(&demand, true).unwrap(), reduction);
        sector
            .certify(&point, &fields, &demand, &reduction)
            .unwrap();
        // Another value of the dimension, then another prime (with its own
        // fields): the structure replays, the masters are those of a fresh
        // learn, and the reduction passes the certificate.
        for (prime, d) in [(PRIME, d2), (PRIME_2, d1)] {
            let point = sector.point(prime, d);
            let fields = sector.fields(&point);
            let fresh = sector.learn(&point, &fields);
            let replayed = sector.replay(&structure, &point, &fields).unwrap();
            let (demand, reduction) = sector.demand(&fresh, 5);
            let there = replayed.reduce_with(&demand, true).unwrap();
            assert_eq!(there.masters, reduction.masters, "prime {prime} d {d}");
            sector.certify(&point, &fields, &demand, &there).unwrap();
            assert_eq!(replayed.free_columns(), fresh.free_columns());
        }
    }
}

#[test]
fn several_right_hand_sides_share_one_solution() {
    let sector = &three_loop_sectors()[0];
    let point = sector.point(PRIME, d_value());
    let fields = sector.fields(&point);
    let learned = sector.learn(&point, &fields);
    let mut random = Random(77);
    let demands: Vec<Vec<WeightedIntegral>> = (0..3)
        .map(|_| random_demand(&learned, 2, 1, 4, &mut random))
        .collect();
    let all = learned.reduce_all(&demands, true).unwrap();
    for (demand, reduction) in demands.iter().zip(&all) {
        assert_eq!(&learned.reduce_with(demand, true).unwrap(), reduction);
        sector.certify(&point, &fields, demand, reduction).unwrap();
    }
}

#[test]
fn a_changed_structure_is_refused() {
    let sector = &three_loop_sectors()[3];
    let point = sector.point(PRIME, d_value());
    let fields = sector.fields(&point);
    // The elimination front, and the peel: their structures are different.
    let with_peel = |peel: bool| {
        LearnedSector::learn(
            &fields,
            &point,
            &sector.bx,
            &[],
            &LearnOptions {
                peel: Some(peel),
                ..LearnOptions::default()
            },
        )
        .unwrap()
        .structure()
    };
    let good = with_peel(false);
    let blocks = with_peel(true);
    let refused = |structure: &SectorStructure| sector.replay(structure, &point, &fields).is_err();
    assert!(!refused(&good));
    assert!(!refused(&blocks));
    assert!(good.late > 0, "the test sector has late relations");
    let has_late = good.levels.iter().position(|l| !l.late.is_empty()).unwrap();
    assert!(good.levels.iter().any(|l| !l.front.is_empty()));
    assert!(blocks.levels.iter().any(|l| !l.blocks.is_empty()));
    let edit = |change: &dyn Fn(&mut SectorStructure)| {
        let mut structure = good.clone();
        change(&mut structure);
        structure
    };
    let cases: Vec<(&str, SectorStructure)> = vec![
        ("version", edit(&|s| s.version += 1)),
        ("another rank", edit(&|s| s.rank += 1)),
        ("another dot state", edit(&|s| s.states[0][0] += 1)),
        ("another field size", edit(&|s| s.field_sizes[0] += 1)),
        (
            "a late relation dropped",
            edit(&|s| {
                s.levels[has_late].late.pop();
                s.late -= 1;
            }),
        ),
        (
            "a late relation with another pivot",
            edit(&|s| {
                let l = &mut s.levels[has_late].late;
                l[0].pivot ^= 1;
            }),
        ),
        (
            "a free column moved",
            edit(&|s| {
                if let Some(level) = s.levels.iter_mut().find(|l| !l.free.is_empty()) {
                    level.free[0] ^= 1;
                } else {
                    s.free.push(0);
                }
            }),
        ),
        ("the final free columns changed", edit(&|s| s.free.push(1))),
        (
            "a front row dropped",
            edit(&|s| {
                let level = s.levels.iter_mut().find(|l| !l.front.is_empty()).unwrap();
                level.front.pop();
            }),
        ),
        (
            "a front row of another field",
            edit(&|s| {
                let level = s.levels.iter_mut().find(|l| !l.front.is_empty()).unwrap();
                level.front[0].field = (level.front[0].field + 1) % s.field_sizes.len() as u32;
            }),
        ),
        (
            "a front that is cleared",
            edit(&|s| {
                let level = s.levels.iter_mut().find(|l| !l.front.is_empty()).unwrap();
                level.front.clear();
            }),
        ),
    ];
    let mut without_block = blocks.clone();
    let level = without_block
        .levels
        .iter_mut()
        .find(|l| !l.blocks.is_empty())
        .unwrap();
    level.blocks.pop();
    assert!(refused(&without_block), "a block dropped");
    let mut other_block = blocks.clone();
    let level = other_block
        .levels
        .iter_mut()
        .find(|l| !l.blocks.is_empty())
        .unwrap();
    level.blocks[0].solved.pop();
    assert!(refused(&other_block), "a solved column dropped");
    for (name, structure) in &cases {
        assert!(refused(structure), "{name} was accepted");
    }
    // Bytes: truncation, other version, trailing bytes.
    let bytes = good.to_bytes().unwrap();
    assert!(SectorStructure::from_bytes(&bytes[..bytes.len() / 2]).is_err());
    assert!(SectorStructure::from_bytes(&[]).is_err());
    let mut longer = bytes.clone();
    longer.push(0);
    assert!(SectorStructure::from_bytes(&longer).is_err());
    // A structure for other fields.
    let other_lines = Sector::new(&LA, &[0, 1, 2, 3, 4, 5, 6], &[(0, 2), (3, 2)], 2, 2);
    let other_fields = other_lines.fields(&point);
    assert!(
        LearnedSector::replay(
            &good,
            &other_fields,
            &point,
            &sector.bx,
            &[],
            &LearnOptions::default(),
            100,
        )
        .is_err()
    );
}

/// The certificate sees every change of the output, and a wrong sign in a used
/// field, in a sector without local masters (where every other check of the
/// solver is blind: it has nothing to compare).
#[test]
fn the_certificate_sees_changed_outputs_and_wrong_fields() {
    for sector in three_loop_sectors() {
        let point = sector.point(PRIME, d_value());
        let fields = sector.fields(&point);
        let learned = sector.learn(&point, &fields);
        let (demand, good) = sector.demand(&learned, 4);
        sector.certify(&point, &fields, &demand, &good).unwrap();
        let fails = |reduction: &SectorReduction| {
            sector.certify(&point, &fields, &demand, reduction).is_err()
        };
        let mut changed = good.clone();
        if let Some(entry) = changed.pushes.first_mut() {
            entry.1 = (entry.1 + 1) % PRIME;
            assert!(fails(&changed));
        }
        let mut dropped = good.clone();
        if dropped.pushes.pop().is_some() {
            assert!(fails(&dropped));
        }
        if let Some(entry) = dropped.masters.first_mut() {
            entry.1 = (entry.1 + 1) % PRIME;
        }
        let mut weight = good.clone();
        let used = weight.multipliers.first_mut().unwrap();
        used.weight = (used.weight + 1) % PRIME;
        assert!(fails(&weight));
        let mut missing = good.clone();
        missing.multipliers.pop();
        assert!(fails(&missing));
        // A wrong demand.
        let mut demand_changed = demand.clone();
        demand_changed[0].1 = (demand_changed[0].1 + 1) % PRIME;
        assert!(
            certify(
                &sector.family,
                &point,
                &fields,
                &demand_changed,
                &good,
                &CertificateOptions::default()
            )
            .is_err()
        );
    }
}

/// The certificate's reason to exist: a wrong sign in a used field of a sector
/// without local masters passes the learn and all of its checks, and is seen
/// only by the integrand identity.
#[test]
fn a_wrong_sign_without_local_masters_is_seen_by_the_certificate_only() {
    let mut silent = 0;
    let mut without_masters = 0;
    let mut cases = 0;
    for sector in three_loop_sectors() {
        let point = sector.point(PRIME, d_value());
        let fields = sector.fields(&point);
        let learned = sector.learn(&point, &fields);
        let (demand, good) = sector.demand(&learned, 5);
        let used: std::collections::BTreeSet<u32> =
            good.multipliers.iter().map(|m| m.field).collect();
        for &field in used.iter().take(6) {
            cases += 1;
            let tampered = fields
                .clone()
                .with_negated_divergence(&point, field as usize);
            let Ok(solver) =
                LearnedSector::learn(&tampered, &point, &sector.bx, &[], &LearnOptions::default())
            else {
                continue;
            };
            let Ok(reduction) = solver.reduce_with(&demand, true) else {
                continue;
            };
            // Learn and the solver's own checks accept it. The certificate must
            // not: the components of the fields are the true ones.
            let used_it = reduction.multipliers.iter().any(|m| m.field == field);
            if used_it && reduction != good {
                silent += 1;
                without_masters += usize::from(good.masters.is_empty());
                assert!(
                    sector
                        .certify(&point, &fields, &demand, &reduction)
                        .is_err(),
                    "field {field}: an accepted wrong reduction is not detected"
                );
            }
        }
    }
    println!(
        "{silent} silent wrong reductions of {cases} tampered fields, {without_masters} of them in sectors without local masters"
    );
    assert!(silent > 0, "no silent case: the test proves nothing");
    assert!(
        without_masters > 0,
        "no silent case in a sector without local masters"
    );
}

// ------------------------------------------------------------ whole sweeps

/// The terminals of one right-hand side on the engine's masters.
fn on_masters<const N: usize>(
    terminals: &[WeightedIntegral],
    values: &BTreeMap<[i16; N], Vec<u64>>,
    masters: usize,
) -> Vec<u64> {
    weighted(terminals, values, masters)
}

/// A demand on all sectors of the family: random integrals of the top and of
/// subsectors, of rank at most `rank`, the first line dotted once.
fn family_demand(
    family: &PFamily,
    top: &[usize],
    count: usize,
    rank: usize,
    seed: u64,
) -> Vec<WeightedIntegral> {
    let slots = family.lines.len();
    let mut random = Random(seed);
    let mut demand = Vec::new();
    for _ in 0..count {
        let mut powers = vec![0i16; slots];
        // A subset of the lines that contains the first ones often.
        let drop = random.next() as usize % 3;
        for (position, &line) in top.iter().enumerate() {
            if position >= drop || drop == 0 {
                powers[line] = 1;
            }
        }
        if random.next().is_multiple_of(2) {
            powers[top[0]] = if powers[top[0]] > 0 { 2 } else { 0 };
        }
        for power in powers.iter_mut().take(slots) {
            if *power <= 0 {
                let exponent = random.next() as usize % (rank + 1);
                *power = -((exponent % 2) as i16) * (random.next() % 2) as i16;
            }
        }
        // Keep the total rank small.
        let total: i32 = powers.iter().map(|&p| i32::from(-p.min(0))).sum();
        if total as usize <= rank {
            demand.push((powers, random.next() % PRIME));
        }
    }
    demand
}

fn cache(
    family: &IntegralFamily,
    structures: Option<std::path::PathBuf>,
    fields: Option<std::path::PathBuf>,
) -> Arc<SweepCache> {
    Arc::new(
        SweepCache::new(
            family,
            SweepCacheOptions {
                structures,
                more_structures: Vec::new(),
                fields,
                keep_fields: true,
            },
        )
        .unwrap(),
    )
}

/// A directory of one test.
fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("tangent-sweep-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Every swept sector of a family: the demand and the terminals reduce to the
/// same combination of the engine's masters.
fn check_sweep<const N: usize>(
    family: &PFamily,
    count: usize,
    rank: usize,
    directory: Option<&std::path::Path>,
) -> SweepResult {
    let top = top_lines(family);
    let first = family_demand(family, &top, count, rank, 0xABCD);
    let second = family_demand(family, &top, 4, rank, 0x77);
    assert!(!first.is_empty() && !second.is_empty());
    check_demands::<N>(family, first, second, directory)
}

/// The demands of one sweep against the engine.
fn check_demands<const N: usize>(
    family: &PFamily,
    first: Vec<WeightedIntegral>,
    second: Vec<WeightedIntegral>,
    directory: Option<&std::path::Path>,
) -> SweepResult {
    let native = family.family();
    let point = point(&native);
    let options = SweepOptions {
        top: top_lines(family),
        workers: 4,
        cache: directory.map(|d| cache(&native, Some(d.join("structs")), None)),
        checkpoints: directory.map(|d| d.join("checkpoints")),
        replay_relations: 400,
        ..SweepOptions::default()
    };
    let result = sweep(&native, &point, &[first.clone(), second.clone()], &options).unwrap();
    for (demand, terminals) in [&first, &second].into_iter().zip(&result.terminals) {
        let terminals: Vec<WeightedIntegral> =
            terminals.iter().map(|(k, v)| (k.clone(), *v)).collect();
        let mut all: Vec<[i16; N]> = demand
            .iter()
            .chain(&terminals)
            .map(|(powers, _)| powers.as_slice().try_into().unwrap())
            .collect();
        all.sort_unstable();
        all.dedup();
        let (masters, values) = closed_engine(native.clone(), &all);
        assert_eq!(
            on_masters(demand, &values, masters.len()),
            on_masters(&terminals, &values, masters.len()),
            "{}: demand and terminals differ",
            family.name
        );
        assert!(!terminals.is_empty());
    }
    result
}

#[test]
fn a_whole_family_sweeps_like_the_engine() {
    let result = check_sweep::<9>(&LA, 14, 2, None);
    // Every reduction was certified, and no sector needed an enlarged box that
    // it did not report.
    assert!(result.sectors.iter().all(|s| s.certified > 0));
    assert!(result.processor_seconds >= 0.0);
    assert!(result.telescoped);
    check_sweep::<9>(&NO, 10, 1, None);
    check_sweep::<9>(&BE, 10, 1, None);
}

/// Families in which every slot is a line of the top sector: the terms of a
/// relation may lose all lines.
#[test]
fn families_without_numerators_sweep_like_the_engine() {
    let demand = |list: &[&[i16]]| -> Vec<WeightedIntegral> {
        list.iter()
            .zip(7u64..)
            .map(|(powers, weight)| (powers.to_vec(), weight * weight))
            .collect()
    };
    check_demands::<2>(
        &BUBBLE,
        demand(&[&[1, 1], &[2, 1], &[3, 2], &[2, 0], &[0, -1]]),
        demand(&[&[1, 3], &[1, -1]]),
        None,
    );
    let result = check_demands::<5>(
        &KITE,
        demand(&[
            &[1, 1, 1, 1, 1],
            &[2, 1, 1, 1, 1],
            &[1, 1, 1, 1, 2],
            &[1, 1, 1, 1, -2],
            &[2, -1, 1, 1, 1],
            &[1, 1, 2, 2, 1],
        ]),
        demand(&[&[1, 0, -1, 1, 1], &[-1, -1, 1, 0, 1]]),
        None,
    );
    assert!(result.telescoped);
    // The kite itself is no master.
    assert!(
        result
            .terminals
            .iter()
            .flat_map(|sum| sum.keys())
            .all(|terminal| terminal.contains(&0))
    );
}

/// The dotted lines of the boxes are those of the sectors: five different ones in
/// one sweep, at most two in a sector.
#[test]
fn sectors_have_their_own_dotted_lines() {
    let demand = vec![
        (vec![1, 0, 2, 0, 2, 1, 1, 0, -1], 3),
        (vec![2, 1, 0, 1, 0, 1, 0, 2, 0], 5),
        (vec![0, 1, 1, 2, 0, 1, 1, 0, 0], 7),
    ];
    let other = vec![
        (vec![1, 0, 1, 0, 2, 2, 1, 0, 0], 11),
        (vec![1, 1, 1, 1, 1, 1, 1, 1, 0], 13),
    ];
    let result = check_demands::<9>(&LA, demand, other, None);
    assert!(result.telescoped && result.terminals[0].len() > 2);
}

/// A sector whose fields of the lowest degree do not close its box is learned
/// with those of the next degree, and replayed with them.
#[test]
fn fields_of_the_next_degree_close_a_box() {
    let native = LA.family();
    let point = point(&native);
    let top = top_lines(&LA);
    let dir = scratch("degrees");
    let demands = [
        vec![
            (vec![1, 1, 1, 1, 1, 1, 1, 1, -4], 3),
            (vec![2, 1, 1, 1, 1, 1, 1, 1, -3], 5),
        ],
        vec![(vec![1, 1, 1, 1, 1, 1, 1, 1, -3], 1)],
    ];
    let run = |cache: Option<Arc<SweepCache>>, learn: bool| -> SweepResult {
        let options = SweepOptions {
            top: top.clone(),
            workers: 4,
            cache,
            learn,
            ..SweepOptions::default()
        };
        sweep(&native, &point, &demands, &options).unwrap()
    };
    let files = || {
        Some(cache(
            &native,
            Some(dir.join("structs")),
            Some(dir.join("fields")),
        ))
    };
    let degrees = |result: &SweepResult| -> Vec<usize> {
        result
            .sectors
            .iter()
            .filter(|sector| sector.lines == top)
            .map(|sector| sector.field_degree)
            .collect()
    };
    let whole = run(None, true);
    assert_eq!(degrees(&whole), [2]);
    // An incomplete set of fields of degree two.
    let full = TangentFields::generate(
        &native,
        &point,
        &top,
        &TangentOptions {
            degree: 2,
            workers: 2,
        },
    )
    .unwrap();
    let few = full.truncated(1);
    assert_eq!(few.action_rank(), 1);
    std::fs::create_dir_all(dir.join("fields")).unwrap();
    std::fs::write(
        dir.join(format!("fields/fields-1-{PRIME}-2-ff.fields")),
        few.to_bytes(&point).unwrap(),
    )
    .unwrap();
    let learned = run(files(), true);
    assert_eq!(degrees(&learned), [3]);
    assert!(learned.sectors.iter().all(|sector| !sector.open));
    let replayed = run(files(), false);
    assert_eq!(degrees(&replayed), [3]);
    assert!(replayed.sectors.iter().all(|sector| sector.replayed));
    assert_eq!(learned.terminals, replayed.terminals);
    // The same element on the engine's masters.
    let lists: Vec<Vec<WeightedIntegral>> = [&whole, &learned]
        .iter()
        .flat_map(|result| &result.terminals)
        .map(|terminals| terminals.iter().map(|(k, v)| (k.clone(), *v)).collect())
        .collect();
    let mut all: Vec<[i16; 9]> = lists
        .iter()
        .flatten()
        .map(|(powers, _)| powers.as_slice().try_into().unwrap())
        .collect();
    all.sort_unstable();
    all.dedup();
    let (masters, values) = closed_engine(native.clone(), &all);
    let reduced: Vec<Vec<u64>> = lists
        .iter()
        .map(|list| on_masters(list, &values, masters.len()))
        .collect();
    assert_eq!(reduced[..2], reduced[2..]);
    assert!(
        reduced
            .iter()
            .all(|row| row.iter().any(|&value| value != 0))
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Sums with dots on every line, in groups of dotted lines.
#[test]
fn exact_sums_have_any_number_of_dotted_lines() {
    use rustred::algebra::ExactAlgebraLimits;
    use rustred::family::IntegralKey;
    use rustred::solver::tangent_sweep::{ExactOptions, ExactRequest, ExactSum, reduce_exact};
    let native = KITE.family();
    let context = native.coefficient_context();
    let limits = ExactAlgebraLimits::default();
    let d = context.parameter("d").unwrap();
    let keys: &[&[i16]] = &[
        &[1, 1, 1, 1, 1],
        &[2, 1, 1, 1, 1],
        &[1, 2, 1, 1, 1],
        &[1, 1, 2, 1, 1],
        &[1, 1, 1, 2, 1],
        &[1, 1, 1, 1, 2],
        &[2, 1, 1, 2, -1],
        &[1, 0, 2, 2, 1],
    ];
    let sum: ExactSum = keys
        .iter()
        .zip(1i64..)
        .map(|(powers, index)| {
            let weight = context
                .try_add(&d, &context.integer(3 * index), limits)
                .unwrap();
            let key = IntegralKey::try_new(powers.iter().map(|&p| i64::from(p))).unwrap();
            (key, weight)
        })
        .collect();
    let request = ExactRequest::new(native.clone(), top_lines(&KITE), vec![sum.clone()]);
    let result = reduce_exact(
        &request,
        &ExactOptions {
            workers: 4,
            ..ExactOptions::default()
        },
    )
    .unwrap();
    let powers =
        |key: &IntegralKey| -> [i16; 5] { std::array::from_fn(|slot| key.powers()[slot] as i16) };
    let mut all: Vec<[i16; 5]> = sum
        .iter()
        .map(|(key, _)| powers(key))
        .chain(result.terminals.iter().map(powers))
        .collect();
    all.sort_unstable();
    all.dedup();
    let (masters, values) = closed_engine(native.clone(), &all);
    let left: Vec<WeightedIntegral> = sum
        .iter()
        .map(|(key, weight)| (powers(key).to_vec(), at_point(weight)))
        .collect();
    let right: Vec<WeightedIntegral> = result
        .terminals
        .iter()
        .zip(&result.coefficients[0])
        .map(|(key, coefficient)| (powers(key).to_vec(), at_point(coefficient)))
        .collect();
    let left = on_masters(&left, &values, masters.len());
    assert_eq!(left, on_masters(&right, &values, masters.len()));
    assert!(left.iter().any(|&value| value != 0));
    // One sweep does not take so many dotted lines in one sector.
    let demand: Vec<WeightedIntegral> = keys.iter().map(|key| (key.to_vec(), 1)).collect();
    let options = SweepOptions {
        top: top_lines(&KITE),
        ..SweepOptions::default()
    };
    assert!(sweep(&native, &point(&native), &[demand], &options).is_err());
    // Nor does any a single integral.
    let request = ExactRequest {
        sums: vec![vec![(
            IntegralKey::try_new([2i64; 5]).unwrap(),
            context.integer(1),
        )]],
        ..request
    };
    assert!(reduce_exact(&request, &ExactOptions::default()).is_err());
}

#[test]
fn a_sweep_resumes_and_replays_its_structures() {
    let dir = std::env::temp_dir().join(format!("tangent-sweep-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let first = check_sweep::<9>(&LA, 10, 1, Some(&dir));
    assert!(first.sectors.iter().any(|s| !s.replayed));
    // The checkpoint of the finished sweep is at its end: a rerun of the same
    // request stops at once with the same terminals, the same sectors.
    let again = check_sweep::<9>(&LA, 10, 1, Some(&dir));
    assert_eq!(again.terminals, first.terminals);
    // Without the checkpoint, the structures are replayed, and the terminals
    // of the first demand are the same.
    std::fs::remove_dir_all(dir.join("checkpoints")).unwrap();
    let replayed = check_sweep::<9>(&LA, 10, 1, Some(&dir));
    assert!(
        replayed
            .sectors
            .iter()
            .all(|s| s.replayed || s.enlarged > 0)
    );
    assert_eq!(replayed.terminals, first.terminals);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A checkpoint is of exactly one sweep: family, top sector, box rules, demand,
/// certificate and null right-hand sides. Two families with the same slots and
/// the same demand once shared a checkpoint directory, and the second got the
/// terminals of the first with every check green.
#[test]
fn a_checkpoint_of_another_sweep_is_refused() {
    let dir = std::env::temp_dir().join(format!("tangent-sweep-resume-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let top: Vec<usize> = (0..8).collect();
    // Unit demands that are integrals of every one of the families.
    let demand: Vec<WeightedIntegral> = vec![
        (vec![1, 1, 1, 1, 1, 1, 1, 1, -1], 1),
        (vec![2, 1, 1, 1, 1, 1, 1, 1, 0], 1),
    ];
    let options = || SweepOptions {
        top: top.clone(),
        workers: 2,
        checkpoints: Some(dir.clone()),
        ..SweepOptions::default()
    };
    let run = |family: &PFamily, options: SweepOptions| {
        let native = family.family();
        sweep(
            &native,
            &point(&native),
            std::slice::from_ref(&demand),
            &options,
        )
    };
    let null_rows = |count| NullRows {
        count,
        ..NullRows::default()
    };
    let first = run(&NO, options()).unwrap();
    let refused = |result: Result<SweepResult, SolverError>, what: &str| {
        let error = result.expect_err(what).to_string();
        assert!(error.contains(what), "{error}");
    };
    // The same sweep resumes.
    assert_eq!(run(&NO, options()).unwrap().terminals, first.terminals);
    // Another family with the same demand: refused, and different when fresh.
    refused(run(&BE, options()), "another family");
    let fresh = run(
        &BE,
        SweepOptions {
            checkpoints: None,
            ..options()
        },
    )
    .unwrap();
    assert_ne!(fresh.terminals, first.terminals);
    // Another top sector, other rules, another demand, another certificate.
    refused(
        run(
            &NO,
            SweepOptions {
                top: (0..9).collect(),
                ..options()
            },
        ),
        "another top sector",
    );
    refused(
        run(
            &NO,
            SweepOptions {
                rules: BoxRules::measured().with_rank_margin(8, 3),
                ..options()
            },
        ),
        "other box rules",
    );
    refused(
        run(
            &NO,
            SweepOptions {
                certificate: Some(CertificateOptions {
                    points: 3,
                    ..CertificateOptions::default()
                }),
                ..options()
            },
        ),
        "2 certificate points",
    );
    refused(
        run(
            &NO,
            SweepOptions {
                nulls: null_rows(1),
                ..options()
            },
        ),
        "null right-hand sides",
    );
    refused(
        run(
            &NO,
            SweepOptions {
                cut: vec![0],
                certificate: None,
                ..options()
            },
        ),
        "another cut",
    );
    let native = NO.family();
    let other = vec![demand[0].clone()];
    refused(
        sweep(&native, &point(&native), &[other], &options()),
        "another demand",
    );
    // A sweep with null right-hand sides resumes as well.
    std::fs::remove_dir_all(&dir).unwrap();
    let nulls = || SweepOptions {
        nulls: null_rows(2),
        ..options()
    };
    let with_nulls = run(&NO, nulls()).unwrap();
    assert_eq!(with_nulls.terminals[0], first.terminals[0]);
    assert_eq!(run(&NO, nulls()).unwrap().terminals, with_nulls.terminals);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A stored structure is used only when its box holds the demand with the
/// margin of the rules; otherwise the sector is learned as in a fresh run.
#[test]
fn a_replay_keeps_the_margin_of_a_fresh_run() {
    let dir = std::env::temp_dir().join(format!("tangent-sweep-margin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let native = LA.family();
    let point = point(&native);
    let top: Vec<usize> = (0..8).collect();
    let run = |rank: i16, stored: bool| {
        let demand: Vec<WeightedIntegral> = vec![(vec![1, 1, 1, 1, 1, 1, 1, 1, -rank], 1)];
        sweep(
            &native,
            &point,
            &[demand],
            &SweepOptions {
                top: top.clone(),
                workers: 2,
                cache: stored.then(|| cache(&native, Some(dir.clone()), None)),
                // A margin everywhere, so that a box reaches beyond its demand.
                rules: (4..=8).fold(BoxRules::measured(), |rules, lines| {
                    rules.with_rank_margin(lines, 2)
                }),
                ..SweepOptions::default()
            },
        )
        .unwrap()
    };
    let boxes = |result: &SweepResult| -> BTreeMap<Vec<usize>, usize> {
        result
            .sectors
            .iter()
            .map(|sector| (sector.lines.clone(), sector.rank))
            .collect()
    };
    let low = run(2, true);
    let fresh = run(3, false);
    assert!(boxes(&low)[&top] < boxes(&fresh)[&top]);
    // The boxes of the first run hold the demand of the second one, but not
    // with the margin: learned again, as in a fresh run.
    let second = run(3, true);
    let sector = |result: &SweepResult, lines: &Vec<usize>| {
        result
            .sectors
            .iter()
            .find(|sector| sector.lines == *lines)
            .expect("the sector")
            .clone()
    };
    assert!(!sector(&second, &top).replayed);
    for (lines, rank) in boxes(&fresh) {
        assert!(boxes(&second)[&lines] >= rank, "{lines:?}");
    }
    assert_eq!(second.terminals, fresh.terminals);
    // Now the stored boxes are large enough, also for the first demand.
    let third = run(3, true);
    assert!(third.sectors.iter().all(|sector| sector.replayed));
    assert_eq!(third.terminals, fresh.terminals);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Structure files of format 2: the boxes of several ranks of a sector are kept side
/// by side and the smallest that holds a demand is replayed; a record whose fields
/// are in another order replays; a record of another family or of other fields is an
/// error where nothing is learned, and is learned again and replaced where learning
/// is allowed.
#[test]
fn structures_of_several_boxes_side_by_side_and_refused_ones() {
    let dir = scratch("boxes");
    let native = LA.family();
    let point = point(&native);
    let top: Vec<usize> = (0..8).collect();
    let run_in = |dir: &std::path::Path, rank: i16, learn: bool| {
        let demand: Vec<WeightedIntegral> = vec![(vec![1, 1, 1, 1, 1, 1, 1, 1, -rank], 1)];
        let options = SweepOptions {
            top: top.clone(),
            workers: 2,
            cache: Some(cache(&native, Some(dir.to_path_buf()), None)),
            learn,
            ..SweepOptions::default()
        };
        sweep(&native, &point, &[demand], &options)
    };
    let run = |rank: i16, learn: bool| run_in(&dir, rank, learn);
    let of_top = |result: &SweepResult| {
        let sector = result.sectors.iter().find(|sector| sector.lines == top);
        sector.expect("the top sector").clone()
    };
    let low = run(1, true).unwrap();
    let small = of_top(&low).rank;
    let high = run(small as i16 + 1, true).unwrap();
    let large = of_top(&high).rank;
    assert!(small < large);
    let file = |rank: usize| dir.join(format!("sector-ff.r{rank}.structure"));
    assert!(file(small).exists() && file(large).exists());
    // The record says how its box was chosen.
    let original = std::fs::read(file(small)).unwrap();
    let chosen = SectorStructure::from_bytes(&original).unwrap().chosen;
    assert!(
        chosen.start > 0 && chosen.start as usize <= small,
        "{chosen:?}"
    );
    // The smaller box is replayed for the smaller demand; nothing is learned.
    let replayed = |what: &str| {
        let again = run(1, false).unwrap_or_else(|error| panic!("{what}: {error}"));
        assert_eq!(of_top(&again).rank, small, "{what}");
        assert!(!of_top(&again).larger, "{what}");
        assert!(again.sectors.iter().all(|sector| sector.replayed), "{what}");
        assert_eq!(again.terminals, low.terminals, "{what}");
    };
    replayed("both boxes stored");
    let edit = |change: &dyn Fn(&mut SectorStructure)| {
        let mut structure = SectorStructure::from_bytes(&original).unwrap();
        change(&mut structure);
        std::fs::write(file(small), structure.to_bytes().unwrap()).unwrap();
    };
    // The same record with its fields in the reverse order.
    edit(&|structure: &mut SectorStructure| {
        let count = structure.field_ids.len() as u32;
        assert!(count > 1);
        let turn = |field: &mut u32| *field = count - 1 - *field;
        structure.field_ids.reverse();
        structure.field_sizes.reverse();
        for level in &mut structure.levels {
            level
                .blocks
                .iter_mut()
                .for_each(|b| b.fields.iter_mut().for_each(turn));
            level.front.iter_mut().for_each(|row| turn(&mut row.field));
            level.late.iter_mut().for_each(|late| turn(&mut late.field));
        }
    });
    replayed("fields in another order");
    type Change<'a> = (&'a str, &'a dyn Fn(&mut SectorStructure));
    let refused: [Change<'_>; 2] = [
        ("another family", &|structure: &mut SectorStructure| {
            structure.family ^= 1;
        }),
        ("other fields", &|structure: &mut SectorStructure| {
            structure.field_ids.iter_mut().for_each(|id| *id ^= 1);
        }),
    ];
    for (reason, change) in refused {
        edit(change);
        let error = run(1, false).expect_err("refused without learning");
        assert!(error.to_string().contains(reason), "{reason}: {error}");
        let learned = run(1, true).unwrap();
        assert!(!of_top(&learned).replayed, "{reason}");
        assert_eq!(learned.terminals, low.terminals, "{reason}");
        // The record was replaced: it replays again.
        replayed(reason);
    }
    std::fs::remove_dir_all(&dir).unwrap();
    // Only the larger boxes are stored: a sweep that does not learn replays them and
    // says so; one that learns learns the smaller boxes beside them.
    let only_large = scratch("boxes-large");
    run_in(&only_large, small as i16 + 1, true).unwrap();
    let replayed_large = run_in(&only_large, 1, false).unwrap();
    assert_eq!(of_top(&replayed_large).rank, large);
    assert!(of_top(&replayed_large).larger);
    assert!(replayed_large.sectors.iter().all(|sector| sector.replayed));
    let learned = run_in(&only_large, 1, true).unwrap();
    assert!(!of_top(&learned).replayed);
    assert_eq!(of_top(&learned).rank, small);
    let again = run_in(&only_large, 1, false).unwrap();
    assert!(again.sectors.iter().all(|sector| sector.replayed));
    assert_eq!((of_top(&again).rank, of_top(&again).larger), (small, false));
    assert_eq!(again.terminals, low.terminals);
    std::fs::remove_dir_all(&only_large).unwrap();
}

/// The relations among the terminals eliminate them, and the eliminated result
/// still is the same element.
#[test]
fn dependent_terminals_are_eliminated_by_null_right_hand_sides() {
    let native = LA.family();
    let point = point(&native);
    let top: Vec<usize> = (0..LA.lines.len()).filter(|&l| LA.root[l]).collect();
    // Null demands from the engine: an integral minus its reduction to the
    // engine's masters.
    let mut random = Random(5);
    let mut integrals = Vec::new();
    for (powers, _) in family_demand(&LA, &top, 40, 2, random.next()) {
        integrals.push(<[i16; 9]>::try_from(powers.as_slice()).unwrap());
    }
    integrals.sort_unstable();
    integrals.dedup();
    let (masters, values) = engine(native.clone(), &integrals);
    let mut demands: Vec<Vec<WeightedIntegral>> =
        vec![family_demand(&LA, &top, 8, 2, 0x55).into_iter().collect()];
    let reference = demands[0].clone();
    for integral in integrals.iter().take(12) {
        let mut null: Vec<WeightedIntegral> = vec![(integral.to_vec(), 1)];
        for (master, value) in masters.iter().zip(&values[integral]) {
            if *value != 0 {
                null.push((master.to_vec(), PRIME - value));
            }
        }
        demands.push(null);
    }
    let options = SweepOptions {
        top: top.clone(),
        workers: 4,
        certificate: None,
        ..SweepOptions::default()
    };
    let result = sweep(&native, &point, &demands, &options).unwrap();
    let eliminated = result.eliminate(PRIME, 1).unwrap();
    assert!(result.eliminate(PRIME, result.terminals.len()).is_ok());
    assert!(result.eliminate(PRIME, result.terminals.len() + 1).is_err());
    assert_eq!(eliminated.terminals.len(), 1);
    // The eliminated terminals give the same element on the engine's masters.
    let before: Vec<WeightedIntegral> = result.terminals[0]
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    let after: Vec<WeightedIntegral> = eliminated.terminals[0]
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    let mut all: Vec<[i16; 9]> = before
        .iter()
        .chain(&after)
        .map(|(p, _)| <[i16; 9]>::try_from(p.as_slice()).unwrap())
        .collect();
    all.sort_unstable();
    all.dedup();
    let (engine_masters, values) = closed_engine(native, &all);
    assert_eq!(
        on_masters(&before, &values, engine_masters.len()),
        on_masters(&after, &values, engine_masters.len())
    );
    println!(
        "{} terminals, {} relations, {} independent",
        result.terminals[0].len(),
        eliminated.relations,
        eliminated.independent.len()
    );
    let _ = reference;
}

/// Real five-loop sectors, without a cut: a replay at another point and the
/// integrand certificate of the pushes (which no oracle of the local solve
/// sees).
#[test]
#[ignore = "long: T266 sectors without a cut, learned, certified and replayed"]
fn five_loop_sectors_are_certified_without_a_cut() {
    let family = t266();
    let cases: &[(&str, &[usize], usize, usize)] = &[
        // (name, pinned lines, degree, box rank)
        ("no7_8_13", &[7, 8, 13], 2, 6),
        ("no5_7_8", &[5, 7, 8], 2, 6),
        ("no3_5_7_8", &[3, 5, 7, 8], 2, 5),
        ("no5", &[5], 2, 6),
    ];
    for &(name, pins, degree, rank) in cases {
        let lines: Vec<usize> = (0..14).filter(|l| !pins.contains(l)).collect();
        let sector = Sector {
            bx: SectorBox::new(20, &lines, &[(10, 3)], rank, None).unwrap(),
            lines: lines.clone(),
            degree,
            family: family.clone(),
        };
        let point = sector.point(PRIME, 1_685_832_758_911_667_695);
        let fields = sector.fields(&point);
        let started = std::time::Instant::now();
        let learned = LearnedSector::learn(
            &fields,
            &point,
            &sector.bx,
            &[],
            &LearnOptions {
                workers: 8,
                ..LearnOptions::default()
            },
        )
        .unwrap();
        let learn_seconds = started.elapsed().as_secs_f64();
        let mut random = Random(0xC0FFEE);
        let demand = random_demand(&learned, rank - 1, 3, 40, &mut random);
        let started = std::time::Instant::now();
        let reduction = learned.reduce_with(&demand, true).unwrap();
        let reduce_seconds = started.elapsed().as_secs_f64();
        let check = std::time::Instant::now();
        sector
            .certify(&point, &fields, &demand, &reduction)
            .unwrap();
        let check_seconds = check.elapsed().as_secs_f64();
        // A push changed by one is detected.
        let mut changed = reduction.clone();
        if let Some(entry) = changed.pushes.first_mut() {
            entry.1 = (entry.1 + 1) % PRIME;
            assert!(sector.certify(&point, &fields, &demand, &changed).is_err());
        }
        // Replay at another dimension and prime, certified there.
        let structure = learned.structure();
        let bytes = structure.to_bytes().unwrap();
        let prime_2 = PRIME_2;
        let other = sector.point(prime_2, 777_777_777_777);
        let other_fields = sector.fields(&other);
        let replay_started = std::time::Instant::now();
        let replayed = LearnedSector::replay(
            &SectorStructure::from_bytes(&bytes).unwrap(),
            &other_fields,
            &other,
            &sector.bx,
            &[],
            &LearnOptions {
                workers: 8,
                ..LearnOptions::default()
            },
            4_000,
        )
        .unwrap();
        let replay_seconds = replay_started.elapsed().as_secs_f64();
        let there = replayed.reduce_with(&demand, true).unwrap();
        sector
            .certify(&other, &other_fields, &demand, &there)
            .unwrap();
        println!(
            "{name}: {} columns, {} relations used, {} pushes, {} masters, learn {learn_seconds:.1} s, replay {replay_seconds:.1} s, reduce {reduce_seconds:.2} s, certificate {check_seconds:.2} s, structure {} bytes",
            learned.report().columns,
            reduction.relations,
            reduction.pushes.len(),
            reduction.masters.len(),
            bytes.len()
        );
    }
}

/// The telescoped check sees a lost, a doubled and a changed push, which no
/// sector's own certificate sees.
#[test]
fn the_telescoped_check_sees_routing_errors() {
    use rustred::solver::tangent_sweep::SweepFault;
    let native = LA.family();
    let point = point(&native);
    let top: Vec<usize> = (0..LA.lines.len()).filter(|&l| LA.root[l]).collect();
    let demand = family_demand(&LA, &top, 10, 2, 0xABCD);
    let run = |fault| {
        sweep(
            &native,
            &point,
            std::slice::from_ref(&demand),
            &SweepOptions {
                top: top.clone(),
                workers: 2,
                fault,
                ..SweepOptions::default()
            },
        )
    };
    let good = run(None).unwrap();
    assert!(good.telescoped);
    for fault in [
        SweepFault::LostPush,
        SweepFault::DoubledPush,
        SweepFault::ChangedPush,
    ] {
        let error = run(Some(fault)).expect_err("a routing error is not seen");
        assert!(
            error.to_string().contains("telescoped"),
            "{fault:?}: {error}"
        );
    }
}

/// The value of a coefficient at the point of the engine comparisons.
fn at_point(coefficient: &rustred::algebra::Coefficient) -> u64 {
    use symbolica::domains::finite_field::{FiniteFieldCore, ToFiniteField, Zp64};
    let field = Zp64::new(PRIME);
    let value = |polynomial: &rustred::algebra::CoefficientPolynomial| {
        let mut sum = 0u64;
        for term in polynomial {
            let mut product = field.from_element(&term.coefficient.to_finite_field(&field));
            for &exponent in term.exponents {
                product = mul(product, power(d_value(), u64::from(exponent)));
            }
            sum = ((u128::from(sum) + u128::from(product)) % u128::from(PRIME)) as u64;
        }
        sum
    };
    mul(
        value(&coefficient.numerator),
        power(value(&coefficient.denominator), PRIME - 2),
    )
}

/// Exact coefficients: in one call, resumed, and in pieces with point files;
/// against the engine at a point of a prime that the reconstruction need not
/// have used.
#[test]
fn exact_reductions_in_one_call_and_in_pieces() {
    use rustred::algebra::ExactAlgebraLimits;
    use rustred::family::IntegralKey;
    use rustred::solver::tangent_sweep::{
        ExactOptions, ExactOutcome, ExactRequest, ExactSum, TerminalChoice, compute_points,
        estimate_exact, finish_exact, plan_exact, reduce_exact,
    };
    let native = LA.family();
    let context = native.coefficient_context();
    let limits = ExactAlgebraLimits::default();
    let d = context.parameter("d").unwrap();
    let linear = |a: i64, b: i64| {
        let product = context.try_mul(&context.integer(a), &d, limits).unwrap();
        context
            .try_add(&product, &context.integer(b), limits)
            .unwrap()
    };
    let top = top_lines(&LA);
    let sum = |seed: u64| -> ExactSum {
        family_demand(&LA, &top, 5, 2, seed)
            .into_iter()
            .enumerate()
            .map(|(index, (powers, _))| {
                let index = index as i64;
                let weight = context
                    .try_div(&linear(index + 1, -3), &linear(2, 2 * index - 7), limits)
                    .unwrap();
                let key = IntegralKey::try_new(powers.iter().map(|&p| i64::from(p))).unwrap();
                (key, weight)
            })
            .collect()
    };
    let request = ExactRequest::new(native.clone(), top.clone(), vec![sum(0xABCD), sum(0x77)]);
    let dir = scratch("exact");
    let options = ExactOptions {
        workers: 4,
        batch: 4,
        directory: Some(dir.join("whole")),
        ..ExactOptions::default()
    };
    let whole = reduce_exact(&request, &options).unwrap();
    assert_eq!(whole.digest, request.digest().unwrap());
    assert_eq!(whole.report.computed, whole.report.values);
    assert!(whole.report.certified > 0 && whole.report.certified == whole.report.values);
    println!("{:?}", whole.report);
    // Both sides on the engine's masters.
    let powers =
        |key: &IntegralKey| -> [i16; 9] { std::array::from_fn(|slot| key.powers()[slot] as i16) };
    let mut all: Vec<[i16; 9]> = request
        .sums
        .iter()
        .flatten()
        .map(|(key, _)| powers(key))
        .chain(whole.terminals.iter().map(powers))
        .collect();
    all.sort_unstable();
    all.dedup();
    let (masters, values) = closed_engine(native.clone(), &all);
    for (sum, coefficients) in request.sums.iter().zip(&whole.coefficients) {
        let list = |terms: Vec<([i16; 9], u64)>| -> Vec<u64> {
            let terms: Vec<WeightedIntegral> = terms
                .into_iter()
                .map(|(powers, value)| (powers.to_vec(), value))
                .collect();
            on_masters(&terms, &values, masters.len())
        };
        let left = list(
            sum.iter()
                .map(|(key, weight)| (powers(key), at_point(weight)))
                .collect(),
        );
        let right = list(
            whole
                .terminals
                .iter()
                .zip(coefficients)
                .map(|(key, coefficient)| (powers(key), at_point(coefficient)))
                .collect(),
        );
        assert_eq!(left, right);
        assert!(left.iter().any(|&value| value != 0));
    }
    // Resumed: only the verification is computed again.
    let again = reduce_exact(&request, &options).unwrap();
    assert_eq!(again.coefficients, whole.coefficients);
    assert!(again.report.computed <= 1, "{:?}", again.report);
    assert_eq!(
        (again.report.certified, again.report.values),
        (whole.report.values, whole.report.values)
    );
    // The digest: of the sums, not of the order of their terms.
    let mut turned = request.clone();
    turned.sums[0].reverse();
    assert_eq!(turned.digest().unwrap(), whole.digest);
    turned.sums[0].pop();
    assert_ne!(turned.digest().unwrap(), whole.digest);
    assert!(reduce_exact(&turned, &options).is_err(), "another request");
    // Fixed terminals.
    let fixed = |terminals: Vec<IntegralKey>| ExactRequest {
        terminals: TerminalChoice::Fixed(terminals),
        ..request.clone()
    };
    let own = ExactOptions {
        directory: None,
        ..options.clone()
    };
    let mut order = whole.terminals.clone();
    order.reverse();
    let reversed = reduce_exact(&fixed(order.clone()), &own).unwrap();
    assert_eq!(reversed.terminals, order);
    for (a, b) in reversed.coefficients.iter().zip(&whole.coefficients) {
        assert!(a.iter().rev().eq(b));
    }
    assert!(reduce_exact(&fixed(order[1..].to_vec()), &own).is_err());
    // In pieces: files of points until nothing is missing.
    let pieces = ExactOptions {
        directory: Some(dir.join("pieces")),
        ..options.clone()
    };
    let plan = plan_exact(&request, &pieces).unwrap();
    assert_eq!(plan, plan_exact(&request, &pieces).unwrap());
    assert_eq!(plan.terminals(), whole.terminals);
    let mut files = Vec::new();
    let mut rounds = 0;
    let done = loop {
        rounds += 1;
        assert!(rounds < 12, "the pieces do not end");
        match finish_exact(&request, &plan, &pieces, &files).unwrap() {
            ExactOutcome::Done(done) => break done,
            ExactOutcome::Missing(ranges) => {
                assert!(!ranges.is_empty());
                for range in ranges {
                    let file = dir.join(format!("part{}.points", files.len()));
                    let first = compute_points(&request, &plan, &pieces, range, &file).unwrap();
                    if files.is_empty() {
                        // Options with another seed: the values are made with the plan's.
                        let other_seed = ExactOptions {
                            seed: pieces.seed + 1,
                            ..pieces.clone()
                        };
                        let other = dir.join("other-seed.points");
                        compute_points(&request, &plan, &other_seed, range, &other).unwrap();
                        let read = |path: &std::path::Path| std::fs::read(path).unwrap();
                        assert_eq!(read(&other), read(&file));
                    }
                    assert_eq!(first.computed, range.count);
                    assert_eq!(first.certified + first.failed, range.count);
                    // The same range once more: nothing to do.
                    let second = compute_points(&request, &plan, &pieces, range, &file).unwrap();
                    assert_eq!((second.computed, second.known), (0, range.count));
                    assert_eq!(second.certified, first.certified);
                    files.push(file);
                }
            }
        }
    };
    println!("{rounds} rounds, {} files", files.len());
    assert_eq!(done.coefficients, whole.coefficients);
    // Every value is certified, though only the last one was computed here.
    assert_eq!(done.report.certified, done.report.values);
    assert!(done.report.computed == 1 && done.report.values > 30);
    // Without the marks in one of the files its values are not certified.
    let text = std::fs::read_to_string(&files[0]).unwrap();
    let unmarked: String = text
        .lines()
        .map(|line| match line.split_once(" certified #") {
            Some((body, _)) => {
                let sum = blake3::hash(body.as_bytes()).to_hex()[..16].to_string();
                format!("{body} #{sum}\n")
            }
            None => format!("{line}\n"),
        })
        .collect();
    assert_ne!(unmarked, text);
    std::fs::write(&files[0], unmarked).unwrap();
    match finish_exact(&request, &plan, &pieces, &files).unwrap() {
        ExactOutcome::Done(some) => {
            assert_eq!(some.coefficients, whole.coefficients);
            assert!(some.report.certified < some.report.values);
        }
        ExactOutcome::Missing(_) => panic!("nothing is missing"),
    }
    std::fs::write(&files[0], text).unwrap();
    // A file of another plan.
    let other = plan_exact(
        &turned,
        &ExactOptions {
            directory: Some(dir.join("other")),
            ..options.clone()
        },
    )
    .unwrap();
    let there = ExactOptions {
        directory: Some(dir.join("other")),
        ..options
    };
    assert!(finish_exact(&turned, &other, &there, &files).is_err());
    let estimate = estimate_exact(&request).unwrap();
    assert!(estimate.core_hours > 0.0 && estimate.sectors > 10 && estimate.values > 10);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A terminal that the result must not have is eliminated with the relations of a
/// raised set: here by the reduction of the same integral with a dot, which takes
/// its place.
#[test]
fn raised_sets_replace_terminals() {
    use rustred::family::IntegralKey;
    use rustred::solver::tangent_sweep::{
        ExactOptions, ExactRequest, TerminalChoice, reduce_exact,
    };
    let native = KITE.family();
    let context = native.coefficient_context();
    let key = |powers: &[i64]| IntegralKey::try_new(powers.iter().copied()).unwrap();
    let sum = vec![
        (key(&[1, 1, 1, 1, 1]), context.integer(3)),
        (key(&[1, 2, 1, 1, -1]), context.integer(5)),
    ];
    let request = ExactRequest::new(native.clone(), top_lines(&KITE), vec![sum.clone()]);
    let options = ExactOptions {
        workers: 4,
        ..ExactOptions::default()
    };
    let plain = reduce_exact(&request, &options).unwrap();
    let old = plain.terminals[0].clone();
    let mut powers = old.powers().to_vec();
    let line = powers.iter().position(|&power| power == 1).unwrap();
    powers[line] = 2;
    let new = key(&powers);
    let avoiding = ExactRequest {
        terminals: TerminalChoice::Avoiding(vec![old.clone()]),
        ..request.clone()
    };
    // Without the relation there is nothing to eliminate it with.
    assert!(reduce_exact(&avoiding, &options).is_err());
    let raised = ExactRequest {
        raised: vec![vec![new.clone()]],
        ..avoiding
    };
    let result = reduce_exact(&raised, &options).unwrap();
    assert_eq!(result.digest, plain.digest);
    assert!(result.terminals.contains(&new) && !result.terminals.contains(&old));
    let values = |reduction: &rustred::solver::tangent_sweep::ExactReduction| -> Vec<u64> {
        let list: Vec<WeightedIntegral> = reduction
            .terminals
            .iter()
            .zip(&reduction.coefficients[0])
            .map(|(key, coefficient)| {
                let powers = key.powers().iter().map(|&p| p as i16).collect();
                (powers, at_point(coefficient))
            })
            .collect();
        let mut all: Vec<[i16; 5]> = plain
            .terminals
            .iter()
            .chain(&result.terminals)
            .map(|key| std::array::from_fn(|slot| key.powers()[slot] as i16))
            .collect();
        all.sort_unstable();
        all.dedup();
        let (masters, table) = closed_engine(native.clone(), &all);
        on_masters(&list, &table, masters.len())
    };
    assert_eq!(values(&plain), values(&result));
    assert!(values(&plain).iter().any(|&value| value != 0));
    // A plan of other raised sets is refused.
    let dir = scratch("raised");
    let kept = ExactOptions {
        directory: Some(dir.clone()),
        ..options
    };
    reduce_exact(&raised, &kept).unwrap();
    let other = ExactRequest {
        raised: vec![vec![new, old]],
        ..raised
    };
    assert!(reduce_exact(&other, &kept).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The denominators of a five-loop top without triangles (momenta over `k1 .. k5, q`).
const FIVE_LOOP: [[i64; 6]; 20] = [
    [0, -1, 0, 0, 0, 0],
    [0, 0, 0, -1, 0, 0],
    [0, 0, 0, 0, -1, 0],
    [1, 1, -1, -1, 1, -1],
    [0, 1, -1, -1, 1, 0],
    [0, -1, 1, 1, -1, 1],
    [-1, -1, 0, 1, -1, 1],
    [1, 1, 0, -1, 1, 0],
    [0, 0, 1, 1, 0, 0],
    [1, 1, 0, 0, 0, 0],
    [0, 1, -1, -1, 0, 0],
    [-1, 0, 0, 0, 0, 0],
    [0, 0, -1, 0, 0, 0],
    [-1, -1, 0, 1, 0, 0],
    [1, 0, -1, 0, 0, 0],
    [1, 0, 0, -1, 0, 0],
    [1, 0, 0, 0, -1, 0],
    [0, 1, 0, 0, -1, 0],
    [0, 1, 0, 0, 0, -1],
    [0, 0, 0, 1, 0, -1],
];

/// A sector that receives a low degree has a small box, and an integral at its edge
/// stays as a terminal although a larger box reduces it. Such a relation among the
/// terminals must be found at any number of lines: without it the coefficients are
/// valid, not unique, and of a huge degree (one request of this top: at most 55 points
/// with the relations, more than 780 without them).
#[test]
#[ignore = "long: the plan of a request of a five-loop sector of twelve lines"]
fn terminals_at_the_edge_of_small_boxes_are_eliminated() {
    use rustred::family::IntegralKey;
    use rustred::solver::tangent_sweep::{ExactOptions, ExactRequest, TerminalChoice, plan_exact};
    let native = five_loop("p70", &FIVE_LOOP);
    let context = native.coefficient_context();
    let top = [0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 13];
    let corner = |without: &[usize]| {
        let mut powers = [0i64; 20];
        for line in top {
            powers[line] = i64::from(!without.contains(&line));
        }
        powers
    };
    // The integral of degree two that the smallest box of a sector of ten lines leaves.
    let mut edge = corner(&[5, 7]);
    edge[15] = -2;
    let key = |powers: [i64; 20]| IntegralKey::try_new(powers).unwrap();
    let sum = vec![
        (key(edge), context.integer(3)),
        (key(corner(&[])), context.integer(5)),
    ];
    // Nothing else eliminates it, so without its relation this is an error.
    let request = ExactRequest {
        terminals: TerminalChoice::Avoiding(vec![key(edge)]),
        ..ExactRequest::new(native.clone(), top.to_vec(), vec![sum])
    };
    let options = ExactOptions {
        workers: 8,
        ..ExactOptions::default()
    };
    let plan = plan_exact(&request, &options).unwrap();
    assert!(!plan.terminals().contains(&key(edge)));
    assert!(plan.terminals().contains(&key(corner(&[]))));
    // The sector has one master.
    let own: Vec<&IntegralKey> = plan
        .terminals()
        .iter()
        .filter(|terminal| {
            let powers = terminal.powers();
            powers.iter().filter(|&&power| power > 0).count() == 10
                && (0..20).all(|slot| powers[slot] <= 0 || edge[slot] > 0)
        })
        .collect();
    assert_eq!(own, [&key(corner(&[5, 7]))]);
}

/// The null rows take the same relations at every point: another prime finds as many
/// relations among the terminals.
#[test]
fn null_rows_are_the_same_relations_at_every_prime() {
    let native = LA.family();
    let top = top_lines(&LA);
    let demand = family_demand(&LA, &top, 12, 2, 0x51);
    let ranks: Vec<usize> = [PRIME, (1 << 61) - 31, (1 << 62) - 57]
        .into_iter()
        .map(|prime| {
            let point = SweepPoint::new(&native, prime, &[("d", 123_456_789_123)]).unwrap();
            let options = SweepOptions {
                top: top.clone(),
                workers: 4,
                // Few sparse rows: a relation that few of them give must be found by
                // the same ones.
                nulls: NullRows {
                    rows: 1,
                    ..NullRows::of_demands(5)
                },
                ..SweepOptions::default()
            };
            let result = sweep(&native, &point, std::slice::from_ref(&demand), &options).unwrap();
            let zero: Vec<bool> = result.terminals[1..]
                .iter()
                .map(|sum| sum.is_empty())
                .collect();
            println!("{prime}: {zero:?}");
            result.eliminate(prime, 1).unwrap().relations
        })
        .collect();
    assert!(ranks.windows(2).all(|pair| pair[0] == pair[1]), "{ranks:?}");
}

/// Unused here: keeps the box rules visible in one place.
#[test]
fn box_rules_size_the_box() {
    let rules = BoxRules::measured();
    assert_eq!(rules.rank_margin(11), 1);
    assert_eq!(rules.rank_margin(10), 0);
}

// ------------------------------------- caches, cuts, relations, fixed terminals

fn top_lines(family: &PFamily) -> Vec<usize> {
    (0..family.lines.len())
        .filter(|&l| family.root[l])
        .collect()
}

/// Fields from memory, from files and generated ones give the same sweep; a
/// file of another sector, another prime, or with a changed coefficient is
/// refused.
#[test]
fn cached_fields_give_the_same_sweep_and_wrong_files_are_refused() {
    let native = LA.family();
    let point = point(&native);
    let top = top_lines(&LA);
    let demand = family_demand(&LA, &top, 10, 2, 0xABCD);
    let dir = scratch("fields");
    let run = |cache: Arc<SweepCache>| {
        sweep(
            &native,
            &point,
            std::slice::from_ref(&demand),
            &SweepOptions {
                top: top.clone(),
                workers: 2,
                cache: Some(cache),
                ..SweepOptions::default()
            },
        )
        .unwrap()
        .terminals
    };
    let plain = run(cache(&native, None, None));
    let first = cache(&native, None, Some(dir.clone()));
    assert_eq!(run(first.clone()), plain);
    let generated = first.statistics();
    assert!(generated.fields_generated > 0 && generated.fields_from_files == 0);
    assert_eq!(run(first.clone()), plain);
    assert_eq!(
        first.statistics().fields_generated,
        generated.fields_generated
    );
    assert!(first.statistics().fields_from_memory >= generated.fields_generated);
    let second = cache(&native, None, Some(dir.clone()));
    assert_eq!(run(second.clone()), plain);
    assert_eq!(second.statistics().fields_generated, 0);
    assert_eq!(
        second.statistics().fields_from_files,
        generated.fields_generated
    );
    // One set of fields, read back, and what must be refused.
    let lines = top.clone();
    let fields = TangentFields::generate(
        &native,
        &point,
        &lines,
        &TangentOptions {
            degree: 2,
            workers: 2,
        },
    )
    .unwrap();
    let bytes = fields.to_bytes(&point).unwrap();
    let back = TangentFields::from_bytes(&bytes, &native, &point, &lines, 2).unwrap();
    assert_eq!(back.to_bytes(&point).unwrap(), bytes);
    assert_eq!(back.action_rank(), fields.action_rank());
    assert!(TangentFields::from_bytes(&bytes, &native, &point, &lines[1..], 2).is_err());
    assert!(TangentFields::from_bytes(&bytes, &native, &point, &lines, 3).is_err());
    let other = SweepPoint::new(&native, 4_611_686_018_427_387_847, &[("d", 5)]).unwrap();
    assert!(TangentFields::from_bytes(&bytes, &native, &other, &lines, 2).is_err());
    let mut refused = 0;
    for position in (bytes.len() / 4..bytes.len()).step_by(bytes.len() / 23 + 1) {
        let mut bad = bytes.clone();
        bad[position] ^= 1;
        // A changed byte is refused, or (a length, a name of no meaning) read
        // as the same fields.
        match TangentFields::from_bytes(&bad, &native, &point, &lines, 2) {
            Err(_) => refused += 1,
            Ok(read) => assert_eq!(read.to_bytes(&point).unwrap(), bytes),
        }
    }
    assert!(refused > 15, "{refused} tampered files refused");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Several points side by side give what each of them gives alone; a point that
/// fails does not stop the others.
#[test]
fn points_run_side_by_side() {
    let native = LA.family();
    let top = top_lines(&LA);
    let demand = family_demand(&LA, &top, 10, 2, 0xABCD);
    let points: Vec<SweepPoint> = [d_value(), 12_345, 678_901]
        .iter()
        .map(|&d| SweepPoint::new(&native, PRIME, &[("d", d)]).unwrap())
        .collect();
    let dir = scratch("points");
    let options = || SweepOptions {
        top: top.clone(),
        workers: 3,
        rules: BoxRules::measured().with_rank_margin(8, 2),
        cache: Some(cache(&native, Some(dir.clone()), None)),
        ..SweepOptions::default()
    };
    let alone: Vec<_> = points
        .iter()
        .map(|point| sweep(&native, point, std::slice::from_ref(&demand), &options()).unwrap())
        .collect();
    let demands = vec![vec![demand.clone()]; 3];
    let together = sweep_points(&native, &points, &demands, &options()).unwrap();
    for (a, b) in alone.iter().zip(&together) {
        let b = b.as_ref().unwrap();
        assert_eq!(a.terminals, b.terminals);
        assert!(b.telescoped);
        assert_eq!(a.sectors.len(), b.sectors.len());
    }
    // A demand whose box would exceed the largest degree fails alone.
    let mut bad = demands.clone();
    bad[1][0].push((vec![1, 1, 1, 1, 1, 1, 1, 1, -27], 1));
    let mixed = sweep_points(&native, &points, &bad, &options()).unwrap();
    assert!(mixed[1].is_err());
    for index in [0, 2] {
        assert_eq!(
            mixed[index].as_ref().unwrap().terminals,
            alone[index].terminals
        );
    }
    // One prime, one demand per point, no checkpoint of several points.
    let other = SweepPoint::new(&native, 4_611_686_018_427_387_847, &[("d", 5)]).unwrap();
    assert!(
        sweep_points(
            &native,
            &[points[0].clone(), other],
            &demands[..2],
            &options()
        )
        .is_err()
    );
    assert!(sweep_points(&native, &points, &demands[..2], &options()).is_err());
    let checkpoints = SweepOptions {
        checkpoints: Some(dir.join("checkpoints")),
        ..options()
    };
    assert!(sweep_points(&native, &points, &demands, &checkpoints).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Fields depend on the kinematic parameters of a family: points that differ in
/// one are refused side by side, a cache keeps the fields of each, and functions
/// of one are refused. (The points once shared the fields of the first one, with
/// wrong terminals and no error when the certificate was off.)
#[test]
fn fields_belong_to_the_kinematic_point() {
    let source = |parameters: &str, dimension: &str| {
        LA.source(1).replace("gram(q,q,1)", "gram(q,q,s)").replace(
            "dimension(d)",
            &format!("parameters({parameters}),\n  dimension({dimension})"),
        )
    };
    let native = Arc::new(compile(&source("d,s", "d")));
    let top = top_lines(&LA);
    let demand: Vec<WeightedIntegral> = vec![
        (vec![1, 1, 1, 2, 1, 1, 1, 1, -2], 3),
        (vec![1, 2, 1, 1, 1, 1, 1, 1, -1], 5),
    ];
    let at = |d: u64, s: u64| SweepPoint::new(&native, PRIME, &[("d", d), ("s", s)]).unwrap();
    let options = |cache| SweepOptions {
        top: top.clone(),
        workers: 2,
        cache: Some(cache),
        certificate: None,
        ..SweepOptions::default()
    };
    let one = std::slice::from_ref(&demand);
    let kept = cache(&native, None, None);
    let mut different = 0;
    let mut last = None;
    for s in [1, 7, 9_999_999_999] {
        let fresh = sweep(
            &native,
            &at(d_value(), s),
            one,
            &options(cache(&native, None, None)),
        )
        .unwrap()
        .terminals;
        let shared = sweep(&native, &at(d_value(), s), one, &options(kept.clone()))
            .unwrap()
            .terminals;
        assert_eq!(fresh, shared, "s = {s}");
        different += usize::from(last.is_some() && last != Some(fresh.clone()));
        last = Some(fresh);
    }
    assert!(different > 0, "the terminals do not depend on s");
    // Side by side: the dimension may differ, s may not.
    let demands = vec![vec![demand.clone()]; 2];
    let together = |points: [SweepPoint; 2]| {
        sweep_points(
            &native,
            &points,
            &demands,
            &options(cache(&native, None, None)),
        )
    };
    assert!(together([at(5, 7), at(6, 7)]).is_ok());
    assert!(together([at(5, 7), at(5, 8)]).is_err());
    // Functions of s, and of a family with two parameters.
    let function = |family: Arc<IntegralFamily>, variable: &str| {
        let asked = demand.clone();
        SweepFunction::new(
            family,
            variable,
            Arc::new(move |_: &SweepPoint| Ok(Some(vec![asked.clone()]))),
            1,
            TerminalBasis::new(Vec::new()).unwrap(),
            SweepOptions {
                top: top.clone(),
                certificate: None,
                ..SweepOptions::default()
            },
            RelationOptions::default(),
            SweepCacheOptions {
                structures: Some(scratch("kinematic")),
                ..SweepCacheOptions::default()
            },
        )
    };
    let only_s = Arc::new(compile(&source("s", "37/10")));
    assert!(function(only_s.clone(), "s").is_err());
    assert!(function(native.clone(), "d").is_err());
    assert!(function(LA.family(), "d").is_ok());
    // Nor does the exact driver take them.
    use rustred::family::IntegralKey;
    use rustred::solver::tangent_sweep::{ExactOptions, ExactRequest, reduce_exact};
    for family in [only_s, native] {
        let one = family.coefficient_context().one();
        let key = IntegralKey::try_new([1i64, 1, 1, 1, 1, 1, 1, 1, -1]).unwrap();
        let request = ExactRequest::new(family, top.clone(), vec![vec![(key, one)]]);
        assert!(matches!(
            reduce_exact(&request, &ExactOptions::default()),
            Err(SolverError::InvalidInput(_))
        ));
    }
    let _ = std::fs::remove_dir_all(scratch("kinematic"));
}

/// With a cut, the terminals are those of the uncut sweep in the sectors that
/// hold the cut lines.
#[test]
fn a_cut_sweep_is_the_uncut_one_above_the_cut() {
    let native = LA.family();
    let point = point(&native);
    let top = top_lines(&LA);
    let demand = family_demand(&LA, &top, 14, 2, 0xABCD);
    let run = |cut: Vec<usize>, certificate| {
        sweep(
            &native,
            &point,
            std::slice::from_ref(&demand),
            &SweepOptions {
                top: top.clone(),
                workers: 2,
                cut,
                certificate,
                ..SweepOptions::default()
            },
        )
    };
    let whole = run(Vec::new(), None).unwrap();
    let mut nonzero = 0;
    for cut in [vec![top[1]], vec![top[0], top[3]], vec![top[2], top[4]]] {
        let here = run(cut.clone(), None).unwrap();
        let above: BTreeMap<Vec<i16>, u64> = whole.terminals[0]
            .iter()
            .filter(|(powers, _)| cut.iter().all(|&line| powers[line] > 0))
            .map(|(powers, value)| (powers.clone(), *value))
            .collect();
        assert_eq!(here.terminals[0], above, "cut {cut:?}");
        assert!(here.sectors.len() < whole.sectors.len());
        nonzero += usize::from(!above.is_empty());
    }
    assert!(nonzero > 0);
    assert!(run(vec![top[1]], Some(CertificateOptions::default())).is_err());
}

/// Null rows: every relation that they give vanishes on the engine's masters,
/// with rows in every sector and with rows limited to the demand's degree;
/// they change neither the boxes nor the terminals of the demand.
#[test]
fn null_rows_are_certified_at_the_level_of_the_integrand() {
    use rustred::solver::tangent_sweep::SweepFault;
    let native = LA.family();
    let point = point(&native);
    let top = top_lines(&LA);
    let demand: Vec<WeightedIntegral> = vec![
        (vec![1, 1, 1, 2, 1, 1, 1, 1, -1], 3),
        (vec![0, 1, 1, 1, 1, 1, 1, 1, -2], 5),
    ];
    let run = |fault: Option<SweepFault>| {
        sweep(
            &native,
            &point,
            std::slice::from_ref(&demand),
            &SweepOptions {
                top: top.clone(),
                workers: 2,
                nulls: NullRows {
                    count: 4,
                    everywhere: true,
                    dots: vec![(top[0], 2)],
                    ..NullRows::default()
                },
                fault,
                ..SweepOptions::default()
            },
        )
    };
    assert!(run(None).is_ok());
    // A null row that is not a sum of relations: refused by the certificate.
    let error = run(Some(SweepFault::ChangedNullRow)).expect_err("a wrong null row is not seen");
    assert!(error.to_string().contains("integrand identity"), "{error}");
}

/// Lines dotted in the boxes of the demands (the plan's closure of open boxes) change
/// the boxes, not the value: demand and terminals are the same element.
#[test]
fn dotted_box_lines_keep_the_value() {
    let native = LA.family();
    let point = point(&native);
    let top = top_lines(&LA);
    let demand = family_demand(&LA, &top, 10, 2, 0x31);
    for box_dots in [vec![(top[1], 2)], vec![(top[1], 2), (top[2], 2)]] {
        let options = SweepOptions {
            top: top.clone(),
            workers: 2,
            box_dots: box_dots.clone(),
            ..SweepOptions::default()
        };
        let result = sweep(&native, &point, std::slice::from_ref(&demand), &options).unwrap();
        assert!(result.telescoped);
        let terminals: Vec<WeightedIntegral> = result.terminals[0]
            .iter()
            .map(|(powers, value)| (powers.clone(), *value))
            .collect();
        let mut all: Vec<[i16; 9]> = demand
            .iter()
            .chain(&terminals)
            .map(|(powers, _)| powers.as_slice().try_into().unwrap())
            .collect();
        all.sort_unstable();
        all.dedup();
        let (masters, values) = closed_engine(native.clone(), &all);
        assert_eq!(
            on_masters(&demand, &values, masters.len()),
            on_masters(&terminals, &values, masters.len()),
            "{box_dots:?}"
        );
        // The dotted lines are in the boxes of the sectors that hold them.
        let top_sector = result.sectors.iter().find(|s| s.lines == top).unwrap();
        assert!(top_sector.states > 1, "{box_dots:?}");
    }
}

#[test]
fn null_rows_are_relations_and_do_not_enlarge_the_boxes_of_a_demand() {
    let native = LA.family();
    let point = point(&native);
    let top = top_lines(&LA);
    // A demand in one subsector: most sectors have none.
    let demand: Vec<WeightedIntegral> = vec![
        (vec![0, 1, 1, 2, 1, 1, 1, 1, -2], 3),
        (vec![0, 1, 1, 1, 1, 1, 1, 1, -1], 5),
    ];
    let run = |nulls: NullRows| {
        sweep(
            &native,
            &point,
            std::slice::from_ref(&demand),
            &SweepOptions {
                top: top.clone(),
                workers: 2,
                nulls,
                ..SweepOptions::default()
            },
        )
        .unwrap()
    };
    let plain = run(NullRows::default());
    let limited = run(NullRows {
        count: 6,
        ..NullRows::default()
    });
    assert_eq!(limited.terminals[0], plain.terminals[0]);
    // The same boxes; further sectors only where the rows' pinched terms lead.
    for a in &plain.sectors {
        let b = limited
            .sectors
            .iter()
            .find(|b| b.lines == a.lines)
            .expect("the same sector");
        assert_eq!((a.rank, a.columns), (b.rank, b.columns), "{:?}", a.lines);
    }
    let everywhere = run(NullRows {
        count: 6,
        everywhere: true,
        dots: vec![(top[0], 2)],
        ..NullRows::default()
    });
    assert!(everywhere.sectors.len() > plain.sectors.len());
    let nulls: Vec<&BTreeMap<Vec<i16>, u64>> = limited.terminals[1..]
        .iter()
        .chain(&everywhere.terminals[1..])
        .collect();
    let mut all: Vec<[i16; 9]> = nulls
        .iter()
        .flat_map(|null| null.keys())
        .map(|powers| powers.as_slice().try_into().unwrap())
        .collect();
    all.sort_unstable();
    all.dedup();
    let (masters, values) = closed_engine(native.clone(), &all);
    for null in nulls {
        let list: Vec<WeightedIntegral> = null.iter().map(|(k, v)| (k.clone(), *v)).collect();
        assert!(
            on_masters(&list, &values, masters.len())
                .iter()
                .all(|&v| v == 0),
            "a null row is not zero"
        );
    }
}

/// A value on fixed independent terminals, and its exact reconstruction in the
/// dimension, against the engine at a point of another prime.
#[test]
fn values_on_fixed_terminals_reconstruct_exactly() {
    use rustred::algebra::reconstruct::{UnivariateOptions, reconstruct_univariate};
    use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
    let native = LA.family();
    let here = point(&native);
    let top = top_lines(&LA);
    // Small integer coefficients: the same rational demand at every prime.
    let demand: Vec<WeightedIntegral> = family_demand(&LA, &top, 6, 2, 0xABCD)
        .into_iter()
        .map(|(powers, value)| (powers, value % 7 + 1))
        .collect();
    let dir = scratch("value");
    let options = SweepOptions {
        top: top.clone(),
        workers: 2,
        certificate: None,
        cache: Some(cache(&native, Some(dir.clone()), None)),
        replay_relations: 200,
        ..SweepOptions::default()
    };
    // Boxes without a margin leave integrals at their edges as terminals; the
    // relations come from a sweep of larger boxes, which reduces them.
    let mut tight = BoxRules::measured();
    let mut wide = BoxRules::measured();
    for lines in 4..=9 {
        tight = tight.with_rank_margin(lines, 0);
        wide = wide.with_rank_margin(lines, 2);
    }
    let options = SweepOptions {
        rules: tight,
        ..options
    };
    let mut result = sweep(&native, &here, std::slice::from_ref(&demand), &options).unwrap();
    let relation_options = RelationOptions {
        nulls: NullRows {
            count: 4,
            dots: vec![(top[0], 2)],
            ..NullRows::default()
        },
        again: result.terminals[0].keys().cloned().collect(),
        rules: wide,
        ..RelationOptions::default()
    };
    let (found, _) = relations(&native, &here, &options, &relation_options).unwrap();
    result.terminals.extend(found);
    let eliminated = result.eliminate(PRIME, 1).unwrap();
    println!(
        "{} terminals, {} relations",
        result.terminals[0].len(),
        eliminated.relations
    );
    let basis = TerminalBasis::new(eliminated.independent.clone()).unwrap();
    let there = value(
        &native,
        &here,
        std::slice::from_ref(&demand),
        &basis,
        &options,
        &relation_options,
    )
    .unwrap();
    assert!(there.expressed.relations >= eliminated.relations);
    let coefficients = &there.expressed.coefficients[0];
    // The same element on the engine's masters.
    let list: Vec<WeightedIntegral> = basis
        .terminals()
        .iter()
        .cloned()
        .zip(coefficients.iter().copied())
        .filter(|(_, value)| *value != 0)
        .collect();
    let mut all: Vec<[i16; 9]> = list
        .iter()
        .chain(&demand)
        .map(|(powers, _)| powers.as_slice().try_into().unwrap())
        .collect();
    all.sort_unstable();
    all.dedup();
    let (masters, values) = closed_engine(native.clone(), &all);
    assert_eq!(
        on_masters(&demand, &values, masters.len()),
        on_masters(&list, &values, masters.len())
    );
    // A basis without one of the terminals is refused.
    let short = TerminalBasis::new(basis.terminals()[1..].to_vec()).unwrap();
    assert!(
        value(
            &native,
            &here,
            std::slice::from_ref(&demand),
            &short,
            &options,
            &relation_options
        )
        .is_err()
    );
    // Reconstruction at other primes, then the value at this one.
    let asked = demand.clone();
    let function = SweepFunction::new(
        native.clone(),
        "d",
        Arc::new(move |_: &SweepPoint| Ok(Some(vec![asked.clone()]))),
        1,
        basis,
        SweepOptions {
            workers: 0,
            cache: None,
            ..options.clone()
        },
        relation_options,
        SweepCacheOptions {
            structures: Some(dir.clone()),
            ..SweepCacheOptions::default()
        },
    )
    .unwrap();
    let outputs = coefficients.len();
    let exact = reconstruct_univariate(
        &function,
        &function,
        &UnivariateOptions {
            bunch: 3,
            parallel_bunches: 2,
            groups: Some(vec![0; outputs]),
            carry_denominators: true,
            split_denominators: true,
            ..UnivariateOptions::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(function.error(), None);
    assert!(exact.report.primes.iter().all(|p| p.prime != PRIME));
    let field = Zp64::new(PRIME);
    let at = field.to_element(d_value());
    for (function, &expected) in exact.functions.iter().zip(coefficients) {
        let value = function.evaluate(&field, &at).expect("no pole");
        assert_eq!(field.from_element(&value), expected);
    }
    println!(
        "{outputs} coefficients, degrees {} / {}, {} primes, known denominators {}",
        exact.report.max_numerator_degree,
        exact.report.max_denominator_degree,
        exact.report.primes.len(),
        exact.report.known_denominators
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

// ------------------------------------------------------------------ estimates

/// User and system seconds of this process.
fn cpu_seconds() -> f64 {
    let text = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let fields: Vec<&str> = text
        .rsplit(')')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .collect();
    [11, 12]
        .iter()
        .filter_map(|&at| fields.get(at)?.parse::<f64>().ok())
        .sum::<f64>()
        / 100.0
}

/// A request of one family: sums of keys given as dots and numerators on the
/// corner of the lines `top`.
struct CostCase {
    name: String,
    family: Arc<IntegralFamily>,
    top: Vec<usize>,
    /// Per sum, per key: `(position among the lines, power)` and
    /// `(position among the other slots, power)`.
    sums: Vec<Vec<KeyShape>>,
}

type KeyShape = (Vec<(usize, i64)>, Vec<(usize, i64)>);

impl CostCase {
    fn request(&self) -> rustred::solver::tangent_sweep::ExactRequest {
        use rustred::family::IntegralKey;
        let slots = self.family.denominator_count();
        let free: Vec<usize> = (0..slots).filter(|s| !self.top.contains(s)).collect();
        let context = self.family.coefficient_context();
        let sums = self
            .sums
            .iter()
            .map(|sum| {
                sum.iter()
                    .zip(1i64..)
                    .map(|((dots, numerators), weight)| {
                        let mut powers = vec![0i64; slots];
                        for &line in &self.top {
                            powers[line] = 1;
                        }
                        for &(line, power) in dots {
                            powers[self.top[line]] = power;
                        }
                        for &(slot, power) in numerators {
                            powers[free[slot % free.len()]] -= power;
                        }
                        let key = IntegralKey::try_new(powers).unwrap();
                        (key, context.integer(weight))
                    })
                    .collect()
            })
            .collect();
        rustred::solver::tangent_sweep::ExactRequest::new(
            self.family.clone(),
            self.top.clone(),
            sums,
        )
    }
}

fn cost_cases() -> Vec<CostCase> {
    use rustred::propagator::families::{P_FAMILIES_V1_JSON, load_p_families};
    use rustred::propagator::presentation::Slot;
    let mut cases = Vec::new();
    let dot = |line: usize| (vec![(line, 2)], vec![]);
    let numerator = |slot: usize, power: i64| (vec![], vec![(slot, power)]);
    let small = || vec![dot(0), numerator(0, 2)];
    let (_, presentations) = load_p_families(P_FAMILIES_V1_JSON).unwrap();
    for p in &presentations {
        let top: Vec<usize> = (0..p.slots.len())
            .filter(|&slot| matches!(p.slots[slot], Slot::Line(_)))
            .collect();
        let name = p.family.name().to_owned();
        let mut add = |label: &str, top: Vec<usize>, sums: Vec<Vec<KeyShape>>| {
            cases.push(CostCase {
                name: format!("{name} {label}"),
                family: p.family.clone(),
                top,
                sums,
            });
        };
        if p.loops < 3 {
            add("small", top, vec![small()]);
            continue;
        }
        add("small", top.clone(), vec![small()]);
        if p.loops == 3 {
            add("rank4", top.clone(), vec![vec![numerator(0, 4)]]);
            add(
                "two dots",
                top.clone(),
                vec![vec![(vec![(0, 2), (3, 2)], vec![(0, 1)])]],
            );
            add(
                "three sums",
                top,
                vec![small(), vec![dot(2)], vec![dot(4), numerator(0, 3)]],
            );
        } else {
            let fewer: Vec<usize> = top[..top.len() - 2].to_vec();
            add("9 lines", fewer, vec![small()]);
            add("rank4", top, vec![vec![numerator(0, 2), numerator(1, 4)]]);
        }
    }
    for (name, family, removed) in [
        ("T266", t266(), &[5usize, 6, 7, 8, 2, 3][..]),
        ("T266b", t266(), &[7, 8, 13, 5, 10][..]),
    ] {
        for count in 2..=removed.len() {
            let gone = &removed[..count];
            let top: Vec<usize> = (0..14).filter(|line| !gone.contains(line)).collect();
            let sums = [
                ("", vec![small()]),
                (
                    " size 6",
                    vec![vec![(vec![(0, 2)], vec![(0, 2), (1, 1), (2, 2)])]],
                ),
                (
                    " size 9",
                    vec![vec![(vec![(0, 3)], vec![(0, 2), (1, 3), (2, 2)])]],
                ),
            ];
            for (label, sums) in sums {
                cases.push(CostCase {
                    name: format!("{name} {} lines{label};", top.len()),
                    family: family.clone(),
                    top: top.clone(),
                    sums,
                });
            }
        }
    }
    cases
}

/// Measured costs (processor seconds on a loaded host) and the estimates.
#[test]
fn estimates_are_near_the_measured_costs() {
    use rustred::solver::tangent_sweep::estimate_exact;
    const MEASURED: [(&str, f64); 18] = [
        ("P3L_LA small", 12.0),
        ("P3L_LA rank4", 11.6),
        ("P3L_LA two dots", 16.9),
        ("P3L_LA three sums", 25.0),
        ("P3L_BE small", 14.8),
        ("P3L_NO small", 16.0),
        ("P3L_NO two dots", 23.7),
        ("P3L_NO three sums", 38.6),
        ("P4L_LA4 9 lines", 56.5),
        ("P4L_LA4 small", 705.0),
        ("P4L_LA4 rank4", 810.0),
        ("T266 8 lines;", 330.0),
        ("T266 8 lines size 6;", 356.0),
        ("T266b 9 lines;", 535.0),
        ("T266 9 lines;", 724.0),
        ("T266b 9 lines size 6;", 387.0),
        ("T266 10 lines;", 2143.0),
        ("T266b 10 lines;", 2269.0),
    ];
    let cases = cost_cases();
    for (name, seconds) in MEASURED {
        let case = cases.iter().find(|case| case.name == name).unwrap();
        let estimate = estimate_exact(&case.request()).unwrap();
        let ratio = estimate.core_hours * 3600.0 / seconds;
        println!(
            "{name}: {:.0} s estimated, {seconds} s measured, {ratio:.2}, {} values, {:.3} s each, learn {:.0} s",
            estimate.core_hours * 3600.0,
            estimate.values,
            estimate.core_hours_per_value * 3600.0,
            estimate.learn_core_hours * 3600.0
        );
        assert!((0.4..2.5).contains(&ratio), "{name}: {ratio}");
    }
}

/// Costs of exact reductions next to their estimates, for the calibration of
/// `estimate_exact` (`COST_ONLY` selects the cases whose name contains it).
#[test]
#[ignore = "long: exact reductions of many requests, with their costs"]
fn measured_costs() {
    use rustred::solver::tangent_sweep::{ExactOptions, estimate_exact, plan_exact, reduce_exact};
    let only = std::env::var("COST_ONLY").unwrap_or_default();
    let workers: usize = std::env::var("COST_WORKERS").map_or(4, |text| text.parse().unwrap());
    for case in cost_cases() {
        if !case.name.contains(&only) {
            continue;
        }
        let request = case.request();
        let estimate = estimate_exact(&request).unwrap();
        // Nonvanishing sectors per number of lines.
        let router = IdentityRouter::shared(&case.family).unwrap();
        let mut sectors = BTreeMap::new();
        for mask in 1u64..1 << case.top.len() {
            let bits = case
                .top
                .iter()
                .enumerate()
                .filter(|(position, _)| mask >> position & 1 == 1)
                .fold(0u64, |bits, (_, &line)| bits | 1 << line);
            if !router.is_zero_bits(bits).unwrap() {
                *sectors.entry(mask.count_ones()).or_insert(0usize) += 1;
            }
        }
        let dir = scratch("cost");
        let options = ExactOptions {
            workers,
            directory: Some(dir.clone()),
            ..ExactOptions::default()
        };
        let before = cpu_seconds();
        plan_exact(&request, &options).unwrap();
        let planned = cpu_seconds();
        let result = reduce_exact(&request, &options).unwrap();
        let done = cpu_seconds();
        std::fs::remove_dir_all(&dir).unwrap();
        println!(
            "COST {}: slots {} lines {} sums {} sectors {sectors:?} terminals {} | plan {:.1} s values {:.1} s of {} at {} primes, degrees {}/{}, sector seconds {:.1} | estimate {:.1} s, {} values, {:.3} s each, learn {:.1} s",
            case.name,
            case.family.denominator_count(),
            case.top.len(),
            case.sums.len(),
            result.terminals.len(),
            planned - before,
            done - planned,
            result.report.values,
            result.report.primes.len(),
            result.report.max_numerator_degree,
            result.report.max_denominator_degree,
            result.report.core_seconds,
            estimate.core_hours * 3600.0,
            estimate.values,
            estimate.core_hours_per_value * 3600.0,
            estimate.learn_core_hours * 3600.0,
        );
    }
}
