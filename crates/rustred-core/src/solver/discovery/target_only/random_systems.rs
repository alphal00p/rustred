//! Random systems for the target-block lift itself (from an independent
//! review of the lift): `materialize_many_factorized`, without its fallback,
//! must return exactly the rows of the full factorized elimination or report
//! a dependent prefix, never a different row; and it returns the same when
//! its targets are finished on other threads. Counts how often the block
//! lift itself answered, so the comparison is known to exercise it.
use crate::algebra::CoefficientContext;
use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};

use super::super::CoefficientVariableOrder;
use crate::solver::inner::{tests::Threads, with_inner_map};
use super::*;

const POOL: [&str; 10] = [
    "1",
    "-2",
    "3/7",
    "d",
    "d+1",
    "e",
    "1/(d-1)",
    "(d+1)/(d-2)",
    "1/(e+d)",
    "(e-3)/(d^2+1)",
];

fn integral(shift: i16) -> Integral<1> {
    Integral::symbolic([shift]).unwrap()
}

/// What one pass over the random systems saw: target sets the block lift
/// answered itself, dependent prefixes it reported, equal errors, and the
/// lifts the lane elimination answered and left to the reducer.
#[derive(Debug, Default)]
struct Seen {
    direct: usize,
    dependent: usize,
    errors: usize,
    answered: usize,
    left: usize,
}

/// Lift random systems with `thresholds(rows, seed)` as the
/// [`ELIMINATION_ROWS`] and [`SHARED_FINISH_ROWS`] of a system of `rows`
/// source rows. A system below its elimination threshold leaves the lane
/// elimination alone; one at it or above takes it for every lift.
fn random_block_rows(thresholds: impl Fn(usize, u64) -> (usize, usize)) -> Seen {
    let context = CoefficientContext::new(["d", "e"]);
    let order = IntegralOrder::new([true], [false]);
    let width = 9i16;
    let mut seen = Seen::default();
    for seed in 0..300u64 {
        let mut random = StdRng::seed_from_u64(0xB10C ^ seed);
        let mut text: Vec<Vec<(i16, String)>> = Vec::new();
        for _ in 0..random.random_range(2..8) {
            let kind = random.random_range(0..10);
            let mut row: Vec<(i16, String)> = if kind < 2 && !text.is_empty() {
                // A multiple of an earlier row, plus tail terms half of the time.
                let previous = text[random.random_range(0..text.len())].clone();
                let mut row: Vec<_> = previous
                    .into_iter()
                    .map(|(shift, c)| (shift, format!("(d-4)*({c})")))
                    .collect();
                if random.random_range(0..2) == 0 && row.iter().all(|(s, _)| *s != 0) {
                    row.push((0, "e".to_owned()));
                }
                row
            } else {
                let mut shifts = (0..random.random_range(1..5))
                    .map(|_| random.random_range(0..width))
                    .collect::<Vec<_>>();
                shifts.sort_unstable();
                shifts.dedup();
                shifts
                    .into_iter()
                    .map(|shift| (shift, POOL[random.random_range(0..POOL.len())].to_owned()))
                    .collect()
            };
            row.sort_by(|a, b| order.compare(&integral(a.0), &integral(b.0)));
            text.push(row);
        }
        let rows: Vec<ExactRow<1>> = text
            .iter()
            .map(|row| {
                row.iter()
                    .map(|(shift, c)| Term {
                        integral: integral(*shift),
                        coefficient: context.coefficient_fixture(c),
                    })
                    .collect()
            })
            .collect();
        let mut columns: Vec<_> = rows.iter().flatten().map(|term| term.integral).collect();
        columns.sort_unstable_by(|a, b| order.compare(a, b));
        columns.dedup();
        let variables =
            FrameVariables::try_new(&rows, CoefficientVariableOrder::Original, &[]).unwrap();
        let full = |targets: &[usize]| {
            factorized::materialize_many(&rows, &columns, &order, targets, &variables, |_| {})
        };
        let pivots: Vec<usize> = (0..columns.len())
            .filter(|&column| full(&[column]).is_ok())
            .collect();
        let (elimination, finish) = thresholds(rows.len(), seed);
        let before = AHEAD.get();
        let mut lifted = false;
        with_thresholds(elimination, finish, || {
            for _ in 0..6 {
                let mut targets = pivots.clone();
                targets.shuffle(&mut random);
                targets.truncate(random.random_range(0..=targets.len().min(4)));
                if random.random_range(0..10) == 0 && !columns.is_empty() {
                    let extra = random.random_range(0..columns.len());
                    if !targets.contains(&extra) {
                        targets.push(extra);
                    }
                }
                lifted |= !targets.is_empty();
                let expected = full(&targets);
                let block =
                    materialize_many_factorized(&rows, &columns, &order, &targets, &variables);
                let threaded = with_inner_map(&Threads(3), || {
                    materialize_many_factorized(&rows, &columns, &order, &targets, &variables)
                });
                assert_eq!(threaded, block, "seed {seed} targets {targets:?}: {text:?}");
                let wrapped = super::super::exact_materialize_target_only_factorized_targets(
                    &rows, &columns, &order, &targets,
                );
                assert_eq!(wrapped, expected, "seed {seed} targets {targets:?}: {text:?}");
                match block {
                    Err(MaterializationError::TargetOnlyDependentPrefix { .. }) => {
                        seen.dependent += 1
                    }
                    block => {
                        assert_eq!(block, expected, "seed {seed} targets {targets:?}: {text:?}");
                        if block.is_ok() {
                            seen.direct += usize::from(!targets.is_empty());
                        } else {
                            seen.errors += 1;
                        }
                    }
                }
            }
        });
        let after = AHEAD.get();
        let (answered, left) = (after.0 - before.0, after.1 - before.1);
        if rows.len() < elimination {
            assert_eq!((answered, left), (0, 0), "seed {seed}: below the threshold");
        } else if lifted {
            assert!(answered + left > 0, "seed {seed}: at the threshold");
        }
        seen.answered += answered;
        seen.left += left;
    }
    seen
}

#[test]
fn random_block_rows_are_the_full_rows_or_a_dependent_prefix() {
    // Every block is "large": the lane elimination answers unless it
    // panicked, ran out of rows or its rows failed the checks.
    let seen = random_block_rows(|_, _| (0, 0));
    eprintln!("random systems, every lift large: {seen:?}");
    assert!(seen.direct > 300 && seen.dependent > 50);
    assert!(
        seen.answered > seen.direct,
        "{} lane answers for {} direct answers",
        seen.answered,
        seen.direct
    );
}

#[test]
fn random_block_rows_below_the_large_lift_thresholds_are_answered_alike() {
    // The production thresholds exceed every system here: the reducer
    // imports each row as it reaches it and every finish runs in place.
    assert!(ELIMINATION_ROWS > 8 && SHARED_FINISH_ROWS > 8);
    let seen = random_block_rows(|_, _| (ELIMINATION_ROWS, SHARED_FINISH_ROWS));
    eprintln!("random systems, every lift small: {seen:?}");
    assert!(seen.direct > 300 && seen.dependent > 50);
    assert_eq!((seen.answered, seen.left), (0, 0));
}

#[test]
fn random_block_rows_at_the_large_lift_thresholds_are_answered_alike() {
    // Every other system has exactly its row count as the elimination
    // threshold (large) and the others one more (small); the finish
    // threshold runs from one row to one more than the rows.
    let seen = random_block_rows(|rows, seed| {
        (
            rows + usize::from(seed % 2 == 1),
            1 + (seed / 2) as usize % (rows + 1),
        )
    });
    eprintln!("random systems, lifts at the thresholds: {seen:?}");
    assert!(seen.direct > 300 && seen.dependent > 50);
    assert!(seen.answered > 100, "{seen:?}");
}
