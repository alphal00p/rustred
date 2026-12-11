//! Random systems for the numerical exact backends (from an independent
//! review of the target-block lift), over Q(d, e), with the structures the
//! target-block lift must survive: rows that are exact multiples of earlier
//! rows (dependent), rows that cancel on every block column and pivot in the
//! tail, rows with no term in the block, empty rows, explicit zero
//! coefficients, and pivots that are small differences of nearly equal
//! coefficients. For random target sets in random order (subsets of the true
//! pivots, plus non-pivot columns) the three numerical exact backends must
//! agree: equal rows in the same encounter order with the same target
//! ordinals, or an error from all of them.
use crate::algebra::CoefficientContext;
use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};

use super::*;

const POOL: [&str; 14] = [
    "1",
    "-1",
    "2",
    "3/7",
    "d",
    "d+1",
    "e",
    "d*e-1",
    "1/(d-1)",
    "(d+1)/(d-2)",
    "1/(e+d)",
    "d^2-e",
    "(e-3)/(d^2+1)",
    "-5*e/(2*d+3)",
];
const SCALES: [&str; 5] = ["2", "-3", "1/2", "d-4", "1/(e+1)"];

type Row = Vec<(i16, String)>;

fn random_row(random: &mut StdRng, powers: i16) -> Row {
    let mut picked = (0..random.random_range(1..6))
        .map(|_| random.random_range(1..=powers))
        .collect::<Vec<_>>();
    picked.sort_unstable();
    picked.dedup();
    picked
        .into_iter()
        .map(|power| {
            (
                power,
                POOL[random.random_range(0..POOL.len())].to_owned(),
            )
        })
        .collect()
}

fn system(random: &mut StdRng, powers: i16) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    for _ in 0..random.random_range(3..9) {
        let kind = random.random_range(0..100);
        let previous = (!rows.is_empty()).then(|| rows[random.random_range(0..rows.len())].clone());
        let row = match (kind, previous) {
            // An exact multiple of an earlier row: dependent everywhere.
            (0..=11, Some(previous)) => {
                let scale = SCALES[random.random_range(0..SCALES.len())];
                previous
                    .into_iter()
                    .map(|(power, c)| (power, format!("({scale})*({c})")))
                    .collect()
            }
            // A multiple of an earlier row plus terms on the easiest integrals only: it cancels
            // on the earlier row's columns and pivots (if at all) in the tail.
            (12..=29, Some(previous)) => {
                let scale = SCALES[random.random_range(0..SCALES.len())];
                let mut row: Row = previous
                    .iter()
                    .map(|(power, c)| (*power, format!("({scale})*({c})")))
                    .collect();
                for power in 1..=random.random_range(1..=3) {
                    let extra = POOL[random.random_range(0..POOL.len())];
                    match row.iter_mut().find(|(p, _)| *p == power) {
                        Some((_, c)) => *c = format!("({c})+({extra})"),
                        None => row.push((power, extra.to_owned())),
                    }
                }
                row
            }
            // An earlier row with one coefficient perturbed by a tiny rational function: the
            // elimination leaves a small difference as the pivot.
            (30..=41, Some(mut previous)) if !previous.is_empty() => {
                let at = random.random_range(0..previous.len());
                previous[at].1 = format!("({})+1/(d^3+e^2+7)", previous[at].1);
                previous
            }
            // No term at all.
            (42..=44, _) => Row::new(),
            // Only the easiest integrals: no term in most target blocks.
            (45..=52, _) => vec![
                (1, POOL[random.random_range(0..POOL.len())].to_owned()),
                (2, POOL[random.random_range(0..POOL.len())].to_owned()),
            ],
            _ => random_row(random, powers),
        };
        let mut row = row;
        // An explicit zero coefficient registers its column without an entry.
        if random.random_range(0..6) == 0 {
            let power = random.random_range(1..=powers);
            if row.iter().all(|(p, _)| *p != power) {
                row.push((power, "0".to_owned()));
            }
        }
        rows.push(row);
    }
    rows
}

/// What one pass over the random systems saw: agreeing lifts (with several
/// targets), agreeing errors, systems with dependent rows, and the lifts the
/// target-block lift's lane elimination took.
#[derive(Debug, Default)]
struct Seen {
    ok: usize,
    multi: usize,
    failed: usize,
    systems_with_dependents: usize,
    eliminated: usize,
}

/// The three backends on random systems, with `thresholds(rows, seed)` as the
/// target-block lift's large-lift thresholds for a system of `rows` rows
/// (see [`crate::solver::discovery::with_thresholds`]).
fn agree(thresholds: impl Fn(usize, u64) -> (usize, usize)) -> Seen {
    let context = CoefficientContext::new(["unused", "d", "e"]);
    let order = IntegralOrder::new([true], [false]);
    let powers = 9i16;
    let integral = |power: i16| Integral::numeric([power]).unwrap();
    let mut seen = Seen::default();
    for seed in 0..400u64 {
        let mut random = StdRng::seed_from_u64(0xD0_0D ^ seed);
        let text = system(&mut random, powers);
        let rows: Vec<ExactRow<1>> = text
            .iter()
            .map(|row| {
                let mut row: ExactRow<1> = row
                    .iter()
                    .map(|(power, c)| Term {
                        integral: integral(*power),
                        coefficient: context.coefficient_fixture(c),
                    })
                    .collect();
                row.sort_by(|a, b| order.compare(&a.integral, &b.integral));
                row
            })
            .collect();
        let lift = |targets: &[Integral<1>], backend| {
            exact_materialize_many_using(&rows, &order, targets, backend)
        };
        // The true pivots: the columns the plain sparse lift recovers alone.
        let pivots: Vec<i16> = (1..=powers)
            .filter(|&power| lift(&[integral(power)], NumericalExactBackend::Sparse).is_ok())
            .collect();
        let independent_rows = {
            // Rank: the largest number of pivots recovered together.
            let all: Vec<_> = pivots.iter().map(|&p| integral(p)).collect();
            lift(&all, NumericalExactBackend::Sparse).map_or(0, |rows| rows.len())
        };
        seen.systems_with_dependents += usize::from(independent_rows < rows.len());
        let (elimination, finish) = thresholds(rows.len(), seed);
        let before = crate::solver::discovery::ahead_counts();
        crate::solver::discovery::with_thresholds(elimination, finish, || {
            for _ in 0..8 {
                let mut targets: Vec<i16> = Vec::new();
                if !pivots.is_empty() {
                    let mut shuffled = pivots.clone();
                    shuffled.shuffle(&mut random);
                    shuffled.truncate(random.random_range(1..=shuffled.len().min(4)));
                    targets = shuffled;
                }
                // Sometimes a column that is no pivot, or absent from the trace, or a repeat.
                match random.random_range(0..12) {
                    0 => targets.push(random.random_range(1..=powers)),
                    1 => targets.push(powers + 3),
                    2 if !targets.is_empty() => targets.push(targets[0]),
                    _ => {}
                }
                if targets.is_empty() {
                    continue;
                }
                let targets: Vec<_> = targets.into_iter().map(integral).collect();
                let sparse = lift(&targets, NumericalExactBackend::Sparse);
                let factorized = lift(&targets, NumericalExactBackend::SparseFactorized);
                let block = lift(&targets, NumericalExactBackend::SparseTargetOnlyFactorized);
                match (&sparse, &factorized, &block) {
                    (Ok(sparse), Ok(factorized), Ok(block)) => {
                        assert_eq!(factorized, sparse, "seed {seed}: {text:?}");
                        assert_eq!(block, sparse, "seed {seed}: {text:?} targets {targets:?}");
                        assert_eq!(block.len(), targets.len());
                        seen.ok += 1;
                        seen.multi += usize::from(targets.len() > 1);
                    }
                    (Err(_), Err(factorized), Err(block)) => {
                        assert_eq!(
                            format!("{block:?}"),
                            format!("{factorized:?}"),
                            "seed {seed}: {text:?}"
                        );
                        seen.failed += 1;
                    }
                    _ => panic!(
                        "seed {seed}: backends disagree on {text:?} targets {targets:?}: sparse {:?} factorized {:?} block {:?}",
                        sparse.as_ref().map(|r| r.len()),
                        factorized.as_ref().map(|r| r.len()),
                        block.as_ref().map(|r| r.len()),
                    ),
                }
            }
        });
        let after = crate::solver::discovery::ahead_counts();
        let eliminated = (after.0 - before.0) + (after.1 - before.1);
        if rows.len() < elimination {
            assert_eq!(eliminated, 0, "seed {seed}: below the threshold");
        }
        seen.eliminated += eliminated;
    }
    seen
}

fn assert_exercised(seen: &Seen) {
    assert!(
        seen.ok > 500 && seen.multi > 200 && seen.failed > 20 && seen.systems_with_dependents > 100,
        "{seen:?}"
    );
}

#[test]
fn random_target_block_lifts_agree_with_the_sparse_and_factorized_lifts() {
    // Every target-block lift is large (the default in tests).
    let seen = agree(|_, _| (0, 0));
    eprintln!("random systems, every lift large: {seen:?}");
    assert_exercised(&seen);
    assert!(seen.eliminated > 500, "{seen:?}");
}

#[test]
fn small_random_target_block_lifts_agree_with_the_sparse_and_factorized_lifts() {
    // Thresholds above every system here: the reducer imports each row as
    // it reaches it and every finish runs in place.
    let seen = agree(|_, _| (usize::MAX, usize::MAX));
    eprintln!("random systems, every lift small: {seen:?}");
    assert_exercised(&seen);
    assert_eq!(seen.eliminated, 0);
}

#[test]
fn random_target_block_lifts_at_the_thresholds_agree_with_the_sparse_and_factorized_lifts() {
    // Every other system has exactly its row count as the elimination
    // threshold (large) and the others one more (small); the finish
    // threshold runs from one row to one more than the rows.
    let seen = agree(|rows, seed| {
        (
            rows + usize::from(seed % 2 == 1),
            1 + (seed / 2) as usize % (rows + 1),
        )
    });
    eprintln!("random systems, lifts at the thresholds: {seen:?}");
    assert_exercised(&seen);
    assert!(seen.eliminated > 200, "{seen:?}");
}
