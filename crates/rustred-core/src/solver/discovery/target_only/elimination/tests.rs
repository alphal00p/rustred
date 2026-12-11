//! The lane elimination against Symbolica's reducer on random block rows:
//! the same end, pivots and `L` rows, serially and with lanes on threads,
//! repeated so that different interleavings are seen. Small primes make
//! accidental zeros, dependent rows and zero leading entries common.
use std::panic::{AssertUnwindSafe, catch_unwind};

use rand::{Rng, SeedableRng, rngs::StdRng};
use symbolica::domains::finite_field::{FiniteFieldCore, Zp};
use symbolica::domains::{Ring, RingOps, Set};
use symbolica::tensors::sparse::{LuLMode, SparseMatrix, SparseRowReducer};

use super::{End, eliminate};
use crate::solver::inner::{tests::Threads, with_inner_map};

type Element = <Zp as Set>::Element;
type Row = (Vec<Element>, Vec<u32>);

/// What the elimination must return: its end, the decided rows' pivots and
/// their `L` rows (column, value), from Symbolica's reducer on the same rows.
type Answer = (End, Vec<u32>, Vec<Vec<(u32, u32)>>);

fn l_rows(field: &Zp, lower: &SparseMatrix<Zp>, rows: usize) -> Vec<Vec<(u32, u32)>> {
    (0..rows)
        .map(|row| {
            let span = lower.row_ptrs()[row]..lower.row_ptrs()[row + 1];
            lower.col_idcs()[span.clone()]
                .iter()
                .zip(&lower.values()[span])
                .map(|(&column, value)| (column, field.from_element(value)))
                .collect()
        })
        .collect()
}

/// Symbolica's reducer row by row to the elimination's end; `None` if it
/// panics.
fn reference(
    field: &Zp,
    columns: u32,
    rows: &[Row],
    target: &[bool],
    wanted: usize,
) -> Option<Answer> {
    catch_unwind(AssertUnwindSafe(|| {
        let mut reducer = SparseRowReducer::new(columns, field.clone(), LuLMode::Full);
        let mut pivots = Vec::new();
        let mut hits = 0;
        let mut end = if wanted == 0 {
            End::Complete
        } else {
            End::Exhausted
        };
        for (row, (values, ids)) in rows.iter().enumerate() {
            if end == End::Complete {
                break;
            }
            let Some(pivot) = reducer.add_row(values, ids) else {
                end = End::Dependent { row };
                break;
            };
            pivots.push(pivot);
            if target.get(pivot as usize).copied().unwrap_or(false) {
                hits += 1;
                if hits == wanted {
                    end = End::Complete;
                }
            }
        }
        let lower = l_rows(field, reducer.l(), pivots.len());
        (end, pivots, lower)
    }))
    .ok()
}

fn answer(
    field: &Zp,
    columns: u32,
    rows: &[Row],
    target: &[bool],
    wanted: usize,
    lanes: usize,
    offer: bool,
) -> Option<Answer> {
    let borrowed = rows
        .iter()
        .map(|(values, ids)| (values.as_slice(), ids.as_slice()))
        .collect::<Vec<_>>();
    let eliminated = eliminate(field, columns, &borrowed, target, wanted, lanes, offer)?;
    assert_eq!(eliminated.lower.nrows() as usize, eliminated.pivots.len());
    assert_eq!(eliminated.lower.ncols() as usize, eliminated.pivots.len());
    let lower = l_rows(field, &eliminated.lower, eliminated.pivots.len());
    Some((eliminated.end, eliminated.pivots, lower))
}

/// Random rows over `columns` columns: sparse rows with sorted distinct
/// columns, some of them multiples or sums of earlier rows (so dependent),
/// with values that are often zero modulo a small prime.
fn random_rows(
    random: &mut StdRng,
    field: &Zp,
    columns: u32,
    count: usize,
    spread: u32,
) -> Vec<Row> {
    let prime = field.get_prime();
    let mut rows: Vec<Row> = Vec::with_capacity(count);
    for _ in 0..count {
        let kind = random.random_range(0..10);
        if kind < 2 && rows.len() >= 2 {
            // A combination of two earlier rows (exact over the field).
            let a = &rows[random.random_range(0..rows.len())];
            let b = &rows[random.random_range(0..rows.len())];
            let (x, y) = (
                field.to_element(random.random_range(0..prime)),
                field.to_element(random.random_range(0..prime)),
            );
            let mut dense = std::collections::BTreeMap::new();
            for (scale, (values, ids)) in [(&x, a), (&y, b)] {
                for (value, &id) in values.iter().zip(ids) {
                    let slot = dense.entry(id).or_insert_with(|| field.zero());
                    *slot = field.add(&*slot, &field.mul(scale, value));
                }
            }
            let (ids, values): (Vec<u32>, Vec<Element>) = dense
                .into_iter()
                .filter(|(_, value)| kind == 0 || !field.is_zero(value))
                .unzip();
            rows.push((values, ids));
            continue;
        }
        let start = random.random_range(0..columns);
        let mut ids = (0..random.random_range(0..6))
            .map(|_| (start + random.random_range(0..spread)).min(columns - 1))
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        let values = ids
            .iter()
            .map(|_| field.to_element(random.random_range(0..prime)))
            .collect();
        rows.push((values, ids));
    }
    rows
}

#[test]
fn lanes_decide_the_reducers_pivots_and_l_rows() {
    let mut seen = [0usize; 4];
    for seed in 0..1500u64 {
        let mut random = StdRng::seed_from_u64(0xE11A ^ seed);
        let field = Zp::new([3, 5, 7, 101, 2_147_483_647][random.random_range(0..5)]);
        let columns = random.random_range(1..14u32);
        let count = random.random_range(0..24usize);
        let rows = random_rows(&mut random, &field, columns, count, 1 + columns / 2);
        let target_len = random.random_range(0..=columns as usize);
        let target = (0..target_len)
            .map(|_| random.random_range(0..3) == 0)
            .collect::<Vec<_>>();
        let wanted = target.iter().filter(|&&wanted| wanted).count();
        let expected = reference(&field, columns, &rows, &target, wanted);
        match &expected {
            None => seen[3] += 1,
            Some((End::Complete, ..)) => seen[0] += 1,
            Some((End::Dependent { .. }, ..)) => seen[1] += 1,
            Some((End::Exhausted, ..)) => seen[2] += 1,
        }
        let check = |got: Option<Answer>, how: &str| match (&expected, got) {
            (Some(expected), Some(got)) => assert_eq!(&got, expected, "seed {seed} {how}"),
            // The reducer panics where a native operation panicked here
            // (the caller then runs the reducer, which reports it).
            (None, None) => {}
            (expected, got) => panic!("seed {seed} {how}: {expected:?} != {got:?}"),
        };
        check(
            answer(&field, columns, &rows, &target, wanted, 1, false),
            "serial",
        );
        check(
            answer(&field, columns, &rows, &target, wanted, 4, true),
            "unmapped lanes",
        );
        for (threads, lanes) in [(2, 2), (3, 8), (4, 16)] {
            let got = with_inner_map(&Threads(threads), || {
                answer(&field, columns, &rows, &target, wanted, lanes, true)
            });
            check(got, &format!("{lanes} lanes on {threads} threads"));
        }
    }
    eprintln!(
        "lane elimination: {} complete, {} dependent, {} exhausted, {} panicking",
        seen[0], seen[1], seen[2], seen[3]
    );
    assert!(seen.iter().all(|&count| count >= 20), "{seen:?}");
}

/// Large blocks, where lanes really reduce rows ahead of each other: the
/// same answer as the reducer however the lanes interleave.
#[test]
fn many_lanes_on_large_blocks_answer_like_the_reducer() {
    let field = Zp::new(2_147_483_647);
    for seed in 0..12u64 {
        let mut random = StdRng::seed_from_u64(0x1A4E ^ seed);
        let columns = random.random_range(150..400u32);
        let count = random.random_range(100..columns as usize);
        let rows = random_rows(&mut random, &field, columns, count, 24);
        let mut target = vec![false; columns as usize];
        for _ in 0..random.random_range(1..12) {
            target[random.random_range(0..columns as usize)] = true;
        }
        let wanted = target.iter().filter(|&&wanted| wanted).count();
        let expected = reference(&field, columns, &rows, &target, wanted).expect("no zero pivots");
        for round in 0..4 {
            let got = with_inner_map(&Threads(8), || {
                answer(&field, columns, &rows, &target, wanted, 16, true)
            });
            assert_eq!(got.as_ref(), Some(&expected), "seed {seed} round {round}");
        }
    }
}

/// Rows whose columns are not strictly increasing are left to the reducer.
#[test]
fn unsorted_rows_are_left_to_the_reducer() {
    let field = Zp::new(101);
    let one = field.one();
    let rows = [(vec![one, one], vec![0, 1]), (vec![one, one], vec![2, 1])];
    let borrowed = rows
        .iter()
        .map(|(values, ids): &Row| (values.as_slice(), ids.as_slice()))
        .collect::<Vec<_>>();
    assert!(eliminate(&field, 3, &borrowed, &[false, false, true], 1, 2, false).is_none());
}

/// Rows 0..=n are unit rows, row n holds the only wanted pivot, and row n+1
/// has a zero leading entry on a column without a pivot. Symbolica's reducer
/// stops at row n and never reads row n+1. `decide` ends the run before it
/// counts row n as decided, so no lane may then take row n+1 as the critical
/// row and invert its zero leading entry (which would report a native panic
/// and leave a completed run to the reducer). Repeated so that a lane reads
/// the decided count between the two.
#[test]
fn no_row_after_the_last_wanted_pivot_is_critical() {
    let field = Zp::new(101);
    let (one, zero) = (field.one(), field.zero());
    let n = 300u32;
    let mut rows: Vec<Row> = (0..=n).map(|k| (vec![one], vec![k])).collect();
    rows.push((vec![zero], vec![n + 1]));
    let columns = n + 3;
    let mut target = vec![false; columns as usize];
    target[n as usize] = true;
    let expected = reference(&field, columns, &rows, &target, 1).expect("the reducer completes");
    assert_eq!(expected.0, End::Complete);
    let rounds = 40_000;
    let mut fallbacks = 0usize;
    for round in 0..rounds {
        let got = with_inner_map(&Threads(4), || {
            answer(&field, columns, &rows, &target, 1, 16, true)
        });
        match got {
            None => fallbacks += 1,
            Some(got) => assert_eq!(got, expected, "round {round}"),
        }
    }
    assert_eq!(fallbacks, 0, "{fallbacks} of {rounds} completed runs were left to the reducer");
}
