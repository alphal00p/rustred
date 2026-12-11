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

#[test]
fn random_block_rows_are_the_full_rows_or_a_dependent_prefix() {
    let context = CoefficientContext::new(["d", "e"]);
    let order = IntegralOrder::new([true], [false]);
    let width = 9i16;
    let (mut direct, mut dependent, mut errors) = (0usize, 0usize, 0usize);
    let ahead_before = super::AHEAD.with(|counts| counts.get());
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
                Err(MaterializationError::TargetOnlyDependentPrefix { .. }) => dependent += 1,
                block => {
                    assert_eq!(block, expected, "seed {seed} targets {targets:?}: {text:?}");
                    if block.is_ok() {
                        direct += usize::from(!targets.is_empty());
                    } else {
                        errors += 1;
                    }
                }
            }
        }
    }
    // Every block here is "large" under test: the lane elimination answers
    // unless it panicked, ran out of rows or its rows failed the checks.
    let ahead = super::AHEAD.with(|counts| counts.get());
    let (answered, left) = (ahead.0 - ahead_before.0, ahead.1 - ahead_before.1);
    eprintln!(
        "random systems: block lift answered {direct} target sets itself, reported {dependent} dependent prefixes, {errors} equal errors; lane elimination answered {answered} lifts, left {left} to the reducer"
    );
    assert!(direct > 300 && dependent > 50);
    assert!(
        answered > direct,
        "{answered} lane answers for {direct} direct answers"
    );
}
