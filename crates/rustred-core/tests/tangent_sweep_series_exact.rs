//! T6 batch 2: exact reductions from one series sweep per prime
//! ([`ExactOptions::series`]) give the coefficients of the scalar reductions, string
//! for string, with the plan and the files of the scalar reduction; the checks see a
//! changed relation, a changed series and a changed function; points at a pole or a
//! special point are refused and others taken; an image with a pole at the check
//! point is checked at another one, never skipped; the series sweeps are certified
//! through the certified scalar values, and only then.

mod support;

use std::path::{Path, PathBuf};

use rustred::algebra::ExactAlgebraLimits;
use rustred::family::IntegralKey;
use rustred::propagator::sweep::SweepReportFile;
use rustred::solver::tangent_sweep::{
    ExactOptions, ExactReduction, ExactRequest, ExactSeriesOptions, ExactSum, SeriesExactReport,
    SeriesFault, TerminalChoice, reduce_exact,
};

use support::p_integrals::{KITE, LA, PFamily};

const PRIME: u64 = (1 << 61) - 1;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// As in `tangent_sweep.rs`: random integrals of the top and of subsectors.
fn family_demand(
    family: &PFamily,
    top: &[usize],
    count: usize,
    rank: usize,
    seed: u64,
) -> Vec<(Vec<i16>, u64)> {
    let slots = family.lines.len();
    let mut random = Random(seed);
    let mut demand = Vec::new();
    for _ in 0..count {
        let mut powers = vec![0i16; slots];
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
        let total: i32 = powers.iter().map(|&p| i32::from(-p.min(0))).sum();
        if total as usize <= rank {
            demand.push((powers, random.next() % PRIME));
        }
    }
    demand
}

fn top_lines(family: &PFamily) -> Vec<usize> {
    (0..family.lines.len())
        .filter(|&l| family.root[l])
        .collect()
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tangent-sweep-series-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The coefficients as the result file writes them.
fn strings(reduction: &ExactReduction) -> Vec<Vec<(String, String)>> {
    reduction
        .coefficients
        .iter()
        .map(|row| {
            row.iter()
                .map(|c| (c.numerator.to_string(), c.denominator.to_string()))
                .collect()
        })
        .collect()
}

fn same(scalar: &ExactReduction, series: &ExactReduction) {
    assert_eq!(series.digest, scalar.digest);
    assert_eq!(series.terminals, scalar.terminals);
    assert_eq!(strings(series), strings(scalar));
    assert_eq!(series.coefficients, scalar.coefficients);
}

fn with_series(options: &ExactOptions, series: ExactSeriesOptions) -> ExactOptions {
    ExactOptions {
        series: Some(series),
        ..options.clone()
    }
}

fn report(reduction: &ExactReduction) -> &SeriesExactReport {
    reduction.report.series.as_ref().expect("a series report")
}

fn plan_json(directory: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(directory.join("plan.json")).unwrap()).unwrap()
}

/// What makes the plan's relations: printed, and returned as
/// `(again, main null rows, raised null rows, null rows of the relation sweeps)`.
fn plan_counts(directory: &Path) -> (usize, usize, usize, usize) {
    let plan = plan_json(directory);
    let count = |name: &str| plan.get(name).and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let again = plan["again"].as_array().map_or(0, Vec::len);
    let nulls = plan["nulls"]["count"].as_u64().unwrap_or(0) as usize;
    let counts = (again, count("main_nulls"), count("raised_nulls"), nulls);
    println!(
        "plan: {} terminals, {} relations, again {}, main nulls {}, raised nulls {}, relation nulls {}, raised sets {}",
        plan["terminals"].as_array().map_or(0, Vec::len),
        count("relations"),
        counts.0,
        counts.1,
        counts.2,
        counts.3,
        plan["raised"].as_array().map_or(0, Vec::len),
    );
    counts
}

/// The sums of `exact_reductions_in_one_call_and_in_pieces`: coefficients
/// `((i + 1) d - 3) / (2 d + 2 i - 7)`; with `pole`, the first one has a factor
/// `1 / (d - 5)` as well.
fn la_request(pole: bool) -> ExactRequest {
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
    let sum = |seed: u64, pole: bool| -> ExactSum {
        family_demand(&LA, &top, 5, 2, seed)
            .into_iter()
            .enumerate()
            .map(|(index, (powers, _))| {
                let index = index as i64;
                let mut weight = context
                    .try_div(&linear(index + 1, -3), &linear(2, 2 * index - 7), limits)
                    .unwrap();
                if pole && index == 0 {
                    weight = context.try_div(&weight, &linear(1, -5), limits).unwrap();
                }
                let key = IntegralKey::try_new(powers.iter().map(|&p| i64::from(p))).unwrap();
                (key, weight)
            })
            .collect()
    };
    let sums = vec![sum(0xABCD, pole), sum(0x77, false)];
    ExactRequest::new(native.clone(), top.clone(), sums)
}

fn options(directory: Option<PathBuf>) -> ExactOptions {
    ExactOptions {
        workers: 4,
        batch: 4,
        directory,
        ..ExactOptions::default()
    }
}

/// Scalar and series reductions in one directory: the same coefficients, string for
/// string; the series read the scalar plan and leave its files as they are. Too few
/// first orders are doubled on the first prime; the later primes take the degrees of
/// the first.
#[test]
fn series_reductions_give_the_scalar_coefficients() {
    let request = la_request(false);
    let dir = scratch("la");
    let work = dir.join("work");
    let options = options(Some(work.clone()));
    let scalar = reduce_exact(&request, &options).unwrap();
    println!("scalar: {:?}", scalar.report);
    plan_counts(&work);
    let read = |path: &Path| std::fs::read(path).unwrap();
    let plan = read(&work.join("plan.json"));
    let points = read(&work.join("points/exact.points"));
    let series = reduce_exact(
        &request,
        &with_series(
            &options,
            ExactSeriesOptions {
                first_orders: 8,
                ..ExactSeriesOptions::default()
            },
        ),
    )
    .unwrap();
    println!("series: {:?}", series.report);
    same(&scalar, &series);
    assert_eq!(read(&work.join("plan.json")), plan);
    assert_eq!(read(&work.join("points/exact.points")), points);
    let found = report(&series);
    assert!(found.primes.len() >= 2, "{found:?}");
    let first = &found.primes[0];
    assert!(first.sweeps >= 2 && first.orders >= first.needed + found.surplus);
    assert!(found.primes[1..].iter().all(|prime| prime.sweeps == 1));
    assert_eq!(
        found.sweeps,
        found.primes.iter().map(|p| p.sweeps).sum::<usize>()
    );
    // The scalar values (the check of every prime and the verification) are certified
    // sweeps, and the series sweeps through them.
    assert_eq!(
        series.report.values,
        found.sweeps + found.check_values + found.verification_values
    );
    assert_eq!(series.report.certified, series.report.values);
    assert!(found.primes.iter().all(|prime| prime.check_points == 1));
    assert!(
        found
            .primes
            .iter()
            .all(|prime| prime.orders <= ExactSeriesOptions::default().max_orders)
    );
    assert!(scalar.report.series.is_none());
    // The scalar reduction is unchanged after the series: resumed from its points.
    let again = reduce_exact(&request, &options).unwrap();
    same(&scalar, &again);
    assert!(again.report.computed <= 1);
    // Without a directory (a plan of its own) and with enough first orders.
    let alone = reduce_exact(
        &request,
        &with_series(&ExactOptions::default(), ExactSeriesOptions::default()),
    )
    .unwrap();
    same(&scalar, &alone);
    assert!(report(&alone).primes.iter().all(|prime| prime.sweeps == 1));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Raised sets, the relations that replace a terminal (`raised_sets_replace_terminals`):
/// the relation sweeps of the series take them too.
#[test]
fn series_take_raised_sets_and_their_relations() {
    let native = KITE.family();
    let context = native.coefficient_context();
    let limits = ExactAlgebraLimits::default();
    let d = context.parameter("d").unwrap();
    let key = |powers: &[i64]| IntegralKey::try_new(powers.iter().copied()).unwrap();
    // A coefficient that depends on the dimension.
    let weight = context
        .try_div(
            &context.try_add(&d, &context.integer(3), limits).unwrap(),
            &context.try_mul(&context.integer(2), &d, limits).unwrap(),
            limits,
        )
        .unwrap();
    let sum = vec![
        (key(&[1, 1, 1, 1, 1]), context.integer(3)),
        (key(&[1, 2, 1, 1, -1]), weight),
    ];
    let request = ExactRequest::new(native.clone(), top_lines(&KITE), vec![sum]);
    let dir = scratch("raised");
    let options = options(Some(dir.join("plain")));
    let plain = reduce_exact(&request, &options).unwrap();
    plan_counts(&dir.join("plain"));
    same(
        &plain,
        &reduce_exact(
            &request,
            &with_series(&options, ExactSeriesOptions::default()),
        )
        .unwrap(),
    );
    let old = plain.terminals[0].clone();
    let mut powers = old.powers().to_vec();
    let line = powers.iter().position(|&power| power == 1).unwrap();
    powers[line] = 2;
    let new = key(&powers);
    let raised = ExactRequest {
        terminals: TerminalChoice::Avoiding(vec![old.clone()]),
        raised: vec![vec![new.clone()]],
        ..request
    };
    let kept = ExactOptions {
        directory: Some(dir.join("raised")),
        ..options
    };
    let scalar = reduce_exact(&raised, &kept).unwrap();
    assert!(scalar.terminals.contains(&new) && !scalar.terminals.contains(&old));
    let counts = plan_counts(&dir.join("raised"));
    println!("{counts:?}");
    let series = reduce_exact(&raised, &with_series(&kept, ExactSeriesOptions::default())).unwrap();
    println!("series: {:?}", series.report);
    same(&scalar, &series);
    assert!(
        report(&series)
            .primes
            .iter()
            .all(|prime| prime.relations == counts_relations(&dir.join("raised")))
    );
    // A changed relation (here the one that eliminates the avoided terminal) is seen.
    let error = reduce_exact(
        &raised,
        &with_series(
            &kept,
            ExactSeriesOptions {
                fault: Some(SeriesFault::ChangedRelation),
                ..ExactSeriesOptions::default()
            },
        ),
    )
    .unwrap_err()
    .to_string();
    println!("changed relation: {error}");
    assert!(
        error.contains("a relation is wrong") || error.contains("d0-series check"),
        "{error}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

fn counts_relations(directory: &Path) -> usize {
    plan_json(directory)["relations"].as_u64().unwrap() as usize
}

/// Every fault is seen: a changed series (by the scalar value at a second point of the
/// prime), a changed function (by the verification at a fresh prime), a changed null
/// row when the plan has null rows in the sweep of the demands. (A changed relation:
/// [`series_take_raised_sets_and_their_relations`], whose plan has one.)
#[test]
fn series_checks_see_changed_series_and_functions() {
    let request = la_request(false);
    let dir = scratch("faults");
    let options = options(Some(dir.join("work")));
    let scalar = reduce_exact(&request, &options).unwrap();
    let (_, main_nulls, ..) = plan_counts(&dir.join("work"));
    let run = |fault: SeriesFault| {
        reduce_exact(
            &request,
            &with_series(
                &options,
                ExactSeriesOptions {
                    fault: Some(fault),
                    ..ExactSeriesOptions::default()
                },
            ),
        )
    };
    let error = run(SeriesFault::ChangedSeries).unwrap_err().to_string();
    println!("changed series: {error}");
    assert!(error.contains("d0-series check"), "{error}");
    let error = run(SeriesFault::ChangedFunction).unwrap_err().to_string();
    println!("changed function: {error}");
    assert!(error.contains("fresh-prime verification failed"), "{error}");
    // A changed null row of the sweep of the demands, when the plan has them.
    match run(SeriesFault::ChangedNullRow) {
        Ok(series) => {
            assert_eq!(main_nulls, 0, "a changed null row was not seen");
            same(&scalar, &series);
        }
        Err(error) => println!("changed null row: {error}"),
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

fn series_at(request: &ExactRequest, options: &ExactOptions, d0: u64) -> ExactReduction {
    reduce_exact(
        request,
        &with_series(
            options,
            ExactSeriesOptions {
                forced_points: vec![d0],
                ..ExactSeriesOptions::default()
            },
        ),
    )
    .unwrap()
}

/// A point at a pole of a coefficient and points where the replay or the elimination
/// differs from a scalar point are refused; the next point is taken.
#[test]
fn series_points_at_poles_and_special_points_are_refused() {
    let request = la_request(true);
    let dir = scratch("refused");
    let options = options(Some(dir.join("work")));
    let scalar = reduce_exact(&request, &options).unwrap();
    // d0 = 5 is a pole of the first sum.
    let series = reduce_exact(
        &request,
        &with_series(
            &options,
            ExactSeriesOptions {
                forced_points: vec![5],
                ..ExactSeriesOptions::default()
            },
        ),
    )
    .unwrap();
    same(&scalar, &series);
    let found = report(&series);
    println!("pole: {found:?}");
    assert!(found.primes.iter().all(|prime| prime.refused >= 1));
    // Small integer dimensions: every one is either taken (and gives the same
    // coefficients) or refused.
    let mut refused = Vec::new();
    for d0 in 0..=8u64 {
        let series = reduce_exact(
            &request,
            &with_series(
                &options,
                ExactSeriesOptions {
                    forced_points: vec![d0],
                    ..ExactSeriesOptions::default()
                },
            ),
        )
        .unwrap();
        same(&scalar, &series);
        if report(&series).primes[0].refused > 0 {
            refused.push(d0);
        }
    }
    println!("refused integer points: {refused:?}");
    assert!(refused.contains(&5));
    println!(
        "why: {:?}",
        report(&series_at(&request, &options, 4)).primes[0].reasons
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The report of a series reduction as the result file has it: with a certificate
/// every value counts as certified (the series sweeps through the certified scalar
/// values that check every image at `d1` and the lifted functions at a fresh prime),
/// so stored data takes it; without one none does, and the series sweeps are
/// uncertified values.
#[test]
fn series_sweeps_are_certified_through_certified_scalar_values() {
    let request = la_request(false);
    let labels = ["0".to_owned(), "1".to_owned()];
    let certified = reduce_exact(
        &request,
        &with_series(&options(None), ExactSeriesOptions::default()),
    )
    .unwrap();
    let found = report(&certified);
    assert!(found.sweeps > 0);
    assert_eq!(certified.report.certified, certified.report.values);
    let file = SweepReportFile::done(&certified, "series", &labels);
    assert_eq!(file.uncertified(), Some(0));
    let plain = reduce_exact(
        &request,
        &with_series(
            &ExactOptions {
                certificate: None,
                ..options(None)
            },
            ExactSeriesOptions::default(),
        ),
    )
    .unwrap();
    same(&certified, &plain);
    assert_eq!(plain.report.certified, 0);
    let file = SweepReportFile::done(&plain, "series", &labels);
    assert_eq!(file.uncertified(), Some(plain.report.values));
}

/// Options without an order to spare are refused before anything runs; the push
/// block width of the series sweeps is that of a series sweep.
#[test]
fn series_options_without_a_surplus_are_refused() {
    assert_eq!(ExactSeriesOptions::default().block, 64);
    let error = reduce_exact(
        &la_request(false),
        &with_series(
            &options(None),
            ExactSeriesOptions {
                surplus: 0,
                ..ExactSeriesOptions::default()
            },
        ),
    )
    .unwrap_err();
    assert!(
        matches!(error, rustred::solver::SolverError::InvalidInput(_)),
        "{error}"
    );
    assert!(error.to_string().contains("surplus"), "{error}");
}

/// An image whose denominator vanishes at the prime's check point `d1` (the test
/// hook makes the first open image count as one) is not skipped: all images are
/// checked again at a fresh `d1`, and with no point left the prime fails.
#[test]
fn an_image_with_a_pole_at_the_check_point_is_checked_at_another() {
    let request = la_request(false);
    let scalar = reduce_exact(&request, &options(None)).unwrap();
    let run = |attempts: usize| {
        reduce_exact(
            &request,
            &with_series(
                &options(None),
                ExactSeriesOptions {
                    fault: Some(SeriesFault::PoleAtCheck),
                    attempts,
                    ..ExactSeriesOptions::default()
                },
            ),
        )
    };
    let series = run(8).unwrap();
    same(&scalar, &series);
    let found = report(&series);
    println!("pole at d1: {found:?}");
    for prime in &found.primes {
        assert_eq!(prime.check_points, 2, "{prime:?}");
        assert!(
            prime
                .reasons
                .iter()
                .any(|reason| reason.starts_with("d1 = ") && reason.contains("has a pole")),
            "{prime:?}"
        );
    }
    assert_eq!(
        found.check_values,
        found
            .primes
            .iter()
            .map(|prime| prime.check_points)
            .sum::<usize>()
    );
    assert_eq!(series.report.certified, series.report.values);
    let error = run(1).unwrap_err().to_string();
    println!("no other point: {error}");
    assert!(
        error.contains("has a pole at the scalar point d1") && error.contains("d0-series check"),
        "{error}"
    );
}

/// Later primes fit every coefficient whose first image has linear factors with small
/// rational roots in its denominator as its series times their product: the same
/// coefficients with fewer orders than full approximants need. A factor that the
/// coefficients lack and a wrong image of such a fit fall back to the full
/// approximant (one order short of it: more orders at the same point; another value at
/// `d1`: fitted in full again), with the same coefficients.
#[test]
fn later_primes_fit_with_known_denominator_factors_and_fall_back() {
    let request = la_request(false);
    let scalar = reduce_exact(&request, &options(None)).unwrap();
    let run = |series: ExactSeriesOptions| {
        reduce_exact(&request, &with_series(&options(None), series)).unwrap()
    };
    let known = run(ExactSeriesOptions::default());
    same(&scalar, &known);
    let found = report(&known);
    println!("known factors: {found:?}");
    assert!(found.primes.len() >= 2, "{found:?}");
    assert_eq!(found.primes[0].known, 0);
    for prime in &found.primes[1..] {
        assert!(prime.known > 0 && prime.fallbacks == 0, "{prime:?}");
        assert!(prime.reduced < prime.needed, "{prime:?}");
        assert!(prime.orders < prime.needed + found.surplus, "{prime:?}");
        assert_eq!(prime.sweeps, 1, "{prime:?}");
    }
    assert_eq!(
        found.known,
        found.primes.iter().map(|prime| prime.known).sum::<usize>()
    );
    // Without them every prime takes the full orders.
    let full = run(ExactSeriesOptions {
        known_denominators: false,
        ..ExactSeriesOptions::default()
    });
    same(&scalar, &full);
    let in_full = report(&full);
    println!("full approximants: {in_full:?}");
    for prime in &in_full.primes[1..] {
        assert_eq!((prime.known, prime.reduced), (0, 0), "{prime:?}");
        assert!(prime.orders >= prime.needed + in_full.surplus, "{prime:?}");
    }
    assert!(
        found.orders < in_full.orders,
        "{} vs {}",
        found.orders,
        in_full.orders
    );
    // A factor that no coefficient has.
    let wrong = run(ExactSeriesOptions {
        fault: Some(SeriesFault::WrongDenominator),
        ..ExactSeriesOptions::default()
    });
    same(&scalar, &wrong);
    println!("wrong factor: {:?}", report(&wrong));
    for prime in &report(&wrong).primes[1..] {
        assert!(prime.fallbacks > 0 && prime.sweeps == 2, "{prime:?}");
    }
    // A wrong image of a fit with the known factors.
    let changed = run(ExactSeriesOptions {
        fault: Some(SeriesFault::ChangedKnownImage),
        ..ExactSeriesOptions::default()
    });
    same(&scalar, &changed);
    println!("changed known image: {:?}", report(&changed));
    for prime in &report(&changed).primes[1..] {
        assert!(prime.fallbacks >= 1, "{prime:?}");
        assert!(
            prime
                .reasons
                .iter()
                .any(|reason| reason.contains("known denominator factors")),
            "{prime:?}"
        );
    }
}

/// The first prime doubles its orders at one point, every series sweep extending the
/// one before (`ExactSeriesOptions::extend`): the same coefficients, the same sweeps
/// and final orders as sweeps from order 0, but only the new orders swept.
#[test]
fn doubled_orders_extend_the_series_at_one_point() {
    let request = la_request(false);
    let scalar = reduce_exact(&request, &options(None)).unwrap();
    let run = |extend: bool| {
        reduce_exact(
            &request,
            &with_series(
                &options(None),
                ExactSeriesOptions {
                    first_orders: 4,
                    extend,
                    ..ExactSeriesOptions::default()
                },
            ),
        )
        .unwrap()
    };
    let extended = run(true);
    same(&scalar, &extended);
    let restarted = run(false);
    same(&scalar, &restarted);
    let (on, off) = (report(&extended), report(&restarted));
    println!("extended: {on:?}");
    println!("restarted: {off:?}");
    let (first, again) = (&on.primes[0], &off.primes[0]);
    let doublings = first.sweeps - 1;
    assert!(doublings >= 2, "{first:?}");
    assert_eq!(first.orders, 4 << doublings, "{first:?}");
    assert_eq!((first.sweeps, first.orders), (again.sweeps, again.orders));
    // Every sweep of a doubling (demands and relations) extended the one before.
    assert!(
        first.extended >= doublings && again.extended == 0,
        "{first:?} {again:?}"
    );
    assert_eq!(on.extended, first.extended);
    // Swept orders: the first prime's final orders once (4, then 4, 8, ... more),
    // against 4 + 8 + ... + its final orders from order 0; the later primes alike.
    assert_eq!(off.orders - on.orders, first.orders - 4);
}
