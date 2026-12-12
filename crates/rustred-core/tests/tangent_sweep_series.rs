//! Series sweeps (`SweepOptions::series`, T6): the demand as a truncated series in
//! `t = d - d0`, every sector solved once at `d0`.
//!
//! - exactness: every terminal's series, Pade-reconstructed and evaluated at an
//!   independent `d1`, is the sweep of values at `d1`, on whole three-loop
//!   lattices (several levels of sectors); order zero is the sweep at `d0`;
//! - negative controls: a series one order short of what its approximant uses,
//!   and a perturbed input, give other values;
//! - order chunks and push block widths change no terminal, bit for bit;
//! - refused options;
//! - the sweep of values is unchanged: a series of one order is it, and its
//!   terminals are those of the engine before series sweeps existed (a digest
//!   taken at RustRed 14460c4e2).
mod support;

use std::sync::Arc;

use rustred::algebra::reconstruct::{Zp, pade, series_quotient, taylor_shift};
use rustred::family::IntegralFamily;
use rustred::solver::SolverError;
use rustred::solver::tangent_sweep::{
    BoxRules, CertificateOptions, Demand, NullRows, SeriesOptions, SeriesResume, SweepCache,
    SweepCacheOptions, SweepOptions, SweepPoint, SweepResult, Terminals, sweep, sweep_points,
};
use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
use symbolica::domains::{Field, RingOps};
use symbolica::prelude::Ring;

use support::p_integrals::{LA, NO, PFamily};

const PRIME: u64 = (1 << 61) - 1;
const D0: u64 = 1_234_567_890_123_456_789;
const D1: u64 = 987_654_321_987_654_321;

/// A demand term: its powers, and the numerator and denominator of its
/// coefficient (polynomials in `d`, modulo p).
type Term = (Vec<i16>, Vec<Zp>, Vec<Zp>);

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

fn top_lines(family: &PFamily) -> Vec<usize> {
    (0..family.lines.len())
        .filter(|&l| family.root[l])
        .collect()
}

/// Random integrals of the top sector and of subsectors, of numerator degree at
/// most `rank`, the first line dotted at times.
fn integrals(family: &PFamily, count: usize, rank: usize, seed: u64) -> Vec<Vec<i16>> {
    let top = top_lines(family);
    let slots = family.lines.len();
    let mut random = Random(seed);
    let mut out = Vec::new();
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
        for power in powers.iter_mut() {
            if *power <= 0 {
                let exponent = random.next() as usize % (rank + 1);
                *power = -((exponent % 2) as i16) * (random.next() % 2) as i16;
            }
        }
        let total: i32 = powers.iter().map(|&p| i32::from(-p.min(0))).sum();
        if total as usize <= rank && !out.contains(&powers) {
            out.push(powers);
        }
    }
    out
}

/// Demands whose coefficients are rational functions of `d`: `(a + b d) / (1 + c
/// d)` per term, so that every order of their series is nonzero.
struct Case {
    family: Arc<IntegralFamily>,
    top: Vec<usize>,
    field: Zp64,
    /// Per demand: the terms with numerator and denominator in `d`.
    terms: Vec<Vec<Term>>,
}

impl Case {
    fn new(family: &PFamily, demands: &[(usize, usize, u64)]) -> Self {
        let field = Zp64::new(PRIME);
        let mut random = Random(0x5EED);
        let mut element = || field.to_element(random.next() % PRIME);
        let terms = demands
            .iter()
            .map(|&(count, rank, seed)| {
                integrals(family, count, rank, seed)
                    .into_iter()
                    .map(|powers| {
                        (
                            powers,
                            vec![element(), element()],
                            vec![field.one(), element()],
                        )
                    })
                    .collect()
            })
            .collect();
        Self {
            family: family.family(),
            top: top_lines(family),
            field,
            terms,
        }
    }

    fn point(&self, d: u64) -> SweepPoint {
        SweepPoint::new(&self.family, PRIME, &[("d", d)]).unwrap()
    }

    /// The demands at `d`.
    fn values(&self, d: u64) -> Vec<Demand> {
        let field = &self.field;
        let d = field.to_element(d);
        let at = |coefficients: &[Zp]| {
            rustred::algebra::reconstruct::poly::horner(field, coefficients, &d)
        };
        self.terms
            .iter()
            .map(|terms| {
                terms
                    .iter()
                    .map(|(powers, numerator, denominator)| {
                        let value = field.mul(&at(numerator), &field.inv(&at(denominator)));
                        (powers.clone(), field.from_element(&value))
                    })
                    .collect()
            })
            .collect()
    }

    /// The series demands of `orders` orders at `D0`: right-hand side `m *
    /// orders + k` is order `k` of demand `m`; `perturb` adds one to order one of
    /// the first term.
    fn series(&self, orders: usize, perturb: bool) -> Vec<Demand> {
        let field = &self.field;
        let d0 = field.to_element(D0);
        let mut out = Vec::new();
        for (m, terms) in self.terms.iter().enumerate() {
            let series: Vec<Vec<Zp>> = terms
                .iter()
                .map(|(_, numerator, denominator)| {
                    series_quotient(
                        field,
                        &taylor_shift(field, numerator, &d0),
                        &taylor_shift(field, denominator, &d0),
                        orders,
                    )
                    .unwrap()
                })
                .collect();
            for k in 0..orders {
                let mut demand = Vec::new();
                for (index, ((powers, _, _), series)) in terms.iter().zip(&series).enumerate() {
                    let mut value = series[k];
                    if perturb && m == 0 && index == 0 && k == 1 {
                        field.add_assign(&mut value, &field.one());
                    }
                    if !field.is_zero(&value) {
                        demand.push((powers.clone(), field.from_element(&value)));
                    }
                }
                out.push(demand);
            }
        }
        out
    }

    fn options(&self, cache: &Arc<SweepCache>) -> SweepOptions {
        SweepOptions {
            top: self.top.clone(),
            workers: 2,
            rules: BoxRules::measured(),
            cache: Some(cache.clone()),
            certificate: None,
            replay_relations: 400,
            ..SweepOptions::default()
        }
    }

    fn cache(&self) -> Arc<SweepCache> {
        Arc::new(
            SweepCache::new(
                &self.family,
                SweepCacheOptions {
                    keep_fields: true,
                    ..SweepCacheOptions::default()
                },
            )
            .unwrap(),
        )
    }
}

/// The options of a series sweep of `orders` orders, replaying.
fn series_options(
    base: &SweepOptions,
    orders: usize,
    width: usize,
    chunk: Option<usize>,
) -> SweepOptions {
    SweepOptions {
        learn: false,
        series: Some(SeriesOptions {
            orders,
            push_block_width: width,
            chunk_orders: chunk,
        }),
        ..base.clone()
    }
}

/// What the gate of one case found.
#[derive(Debug, Default)]
struct Gate {
    terminals: usize,
    mismatches: usize,
    order0_mismatches: usize,
    max_used: usize,
    /// Terminals whose approximant uses at least two orders, and those whose
    /// series one order short gives another value at `d1`.
    short_eligible: usize,
    short_detected: usize,
}

/// Reconstruct every terminal of a series sweep at `t1 = D1 - D0` and compare
/// with the sweep of values at `D1`; order zero with the sweep at `D0`.
fn gate(
    case: &Case,
    series: &SweepResult,
    orders: usize,
    at_d0: &SweepResult,
    at_d1: &SweepResult,
) -> Gate {
    let field = &case.field;
    let t1 = field.sub(&field.to_element(D1), &field.to_element(D0));
    let mut out = Gate::default();
    for m in 0..case.terms.len() {
        let mut keys: Vec<&Vec<i16>> = (0..orders)
            .flat_map(|k| series.terminals[m * orders + k].keys())
            .chain(at_d1.terminals[m].keys())
            .chain(at_d0.terminals[m].keys())
            .collect();
        keys.sort();
        keys.dedup();
        for key in keys {
            out.terminals += 1;
            let coefficient = |terminals: &Terminals| terminals.get(key).copied().unwrap_or(0);
            if coefficient(&series.terminals[m * orders]) != coefficient(&at_d0.terminals[m]) {
                out.order0_mismatches += 1;
            }
            let s: Vec<Zp> = (0..orders)
                .map(|k| field.to_element(coefficient(&series.terminals[m * orders + k])))
                .collect();
            let want = field.to_element(coefficient(&at_d1.terminals[m]));
            let found = pade(field, &s).unwrap();
            out.max_used = out.max_used.max(found.orders_used());
            if found.surplus < 1 || found.evaluate(field, &t1) != Some(want) {
                out.mismatches += 1;
            }
            let used = found.orders_used();
            if used >= 2 {
                out.short_eligible += 1;
                let short = pade(field, &s[..used - 1]).unwrap();
                if short.evaluate(field, &t1) != Some(want) {
                    out.short_detected += 1;
                }
            }
        }
    }
    out
}

/// Learn at `D0`, the sweep of values at `D1` (replaying), and the series sweep
/// of `orders` orders at `D0` (replaying).
fn exactness(case: &Case, orders: usize) -> (Gate, SweepResult) {
    let cache = case.cache();
    let options = case.options(&cache);
    let at_d0 = sweep(&case.family, &case.point(D0), &case.values(D0), &options).unwrap();
    let replay = SweepOptions {
        learn: false,
        ..options.clone()
    };
    let at_d1 = sweep(&case.family, &case.point(D1), &case.values(D1), &replay).unwrap();
    let series_options = series_options(&options, orders, 64, None);
    let series = sweep(
        &case.family,
        &case.point(D0),
        &case.series(orders, false),
        &series_options,
    )
    .unwrap();
    let found = gate(case, &series, orders, &at_d0, &at_d1);
    // Control: a perturbed input changes a reconstructed terminal.
    let perturbed = sweep(
        &case.family,
        &case.point(D0),
        &case.series(orders, true),
        &series_options,
    )
    .unwrap();
    let changed = gate(case, &perturbed, orders, &at_d0, &at_d1);
    assert!(
        changed.mismatches > 0,
        "a perturbed input left every terminal at d1 unchanged"
    );
    (found, series)
}

#[test]
fn series_terminals_are_the_sweep_at_another_dimension() {
    for (family, demands, orders) in [
        (&LA, vec![(14, 2, 0xABCD), (6, 1, 0x77)], 48),
        (&NO, vec![(10, 1, 0x1234)], 48),
    ] {
        let case = Case::new(family, &demands);
        let (found, series) = exactness(&case, orders);
        eprintln!("{}: {found:?}", family.name);
        assert!(found.terminals > 10, "{}: {found:?}", family.name);
        assert_eq!(found.mismatches, 0, "{}: {found:?}", family.name);
        assert_eq!(found.order0_mismatches, 0, "{}: {found:?}", family.name);
        assert!(found.max_used < orders, "{}: {found:?}", family.name);
        assert!(found.short_eligible > 0, "{}: {found:?}", family.name);
        assert_eq!(
            found.short_detected, found.short_eligible,
            "{}: {found:?}",
            family.name
        );
        // Several levels of sectors, each reduced once per order.
        let lines: std::collections::BTreeSet<usize> =
            series.sectors.iter().map(|s| s.lines.len()).collect();
        assert!(lines.len() >= 3, "{}: levels {lines:?}", family.name);
        for sector in &series.sectors {
            let report = sector.series.as_ref().unwrap();
            assert_eq!((report.first_order, report.orders), (0, orders));
            assert!(sector.replayed);
        }
    }
}

/// The terminals of every right-hand side of two sweeps, bit for bit.
fn assert_same(a: &SweepResult, b: &SweepResult, what: &str) {
    assert_eq!(a.terminals.len(), b.terminals.len(), "{what}");
    for (index, (x, y)) in a.terminals.iter().zip(&b.terminals).enumerate() {
        assert_eq!(x, y, "{what}: right-hand side {index}");
    }
}

#[test]
fn order_chunks_and_push_widths_give_the_same_terminals() {
    let case = Case::new(&LA, &[(14, 2, 0xABCD), (6, 1, 0x77)]);
    let orders = 70;
    let demands = case.series(orders, false);
    let point = case.point(D0);
    let cache = case.cache();
    let options = case.options(&cache);
    sweep(&case.family, &point, &case.values(D0), &options).unwrap();
    let reference = sweep(
        &case.family,
        &point,
        &demands,
        &series_options(&options, orders, 64, None),
    )
    .unwrap();
    assert!(reference.terminals.iter().filter(|t| !t.is_empty()).count() > orders);
    for chunk in [1, 7, 16, 64] {
        let chunked = sweep(
            &case.family,
            &point,
            &demands,
            &series_options(&options, orders, 64, Some(chunk)),
        )
        .unwrap();
        assert_same(&reference, &chunked, &format!("chunks of {chunk} orders"));
        let chunks: std::collections::BTreeSet<usize> = chunked
            .sectors
            .iter()
            .map(|s| s.series.as_ref().unwrap().first_order)
            .collect();
        assert_eq!(chunks.len(), orders.div_ceil(chunk), "chunks of {chunk}");
    }
    for width in [1, 8, 32] {
        let other = sweep(
            &case.family,
            &point,
            &demands,
            &series_options(&options, orders, width, None),
        )
        .unwrap();
        assert_same(&reference, &other, &format!("push block width {width}"));
    }
    // One chunk is the series sweep itself: `None` and `K >= N`.
    let whole = sweep(
        &case.family,
        &point,
        &demands,
        &series_options(&options, orders, 64, Some(orders)),
    )
    .unwrap();
    assert_same(&reference, &whole, "a chunk of all orders");
    assert_eq!(whole.sectors.len(), reference.sectors.len());
}

/// Chunks of a sweep that learns (the first chunk learns, the later ones replay
/// its structures), and of points side by side.
#[test]
fn chunks_of_a_learning_sweep_and_of_several_points() {
    let case = Case::new(&NO, &[(10, 1, 0x1234)]);
    let orders = 20;
    let demands = case.series(orders, false);
    let learning = |chunk: Option<usize>| {
        let cache = case.cache();
        let options = SweepOptions {
            learn: true,
            ..series_options(&case.options(&cache), orders, 8, chunk)
        };
        sweep(&case.family, &case.point(D0), &demands, &options).unwrap()
    };
    let reference = learning(None);
    assert!(reference.sectors.iter().any(|s| !s.replayed));
    assert_same(&reference, &learning(Some(3)), "learning, chunks of 3");
    // Two points of the same prime side by side, each with its series.
    let other = 555_555_555_555u64;
    let points = [case.point(D0), case.point(other)];
    let cache = case.cache();
    let options = case.options(&cache);
    sweep(&case.family, &points[0], &case.values(D0), &options).unwrap();
    sweep(&case.family, &points[1], &case.values(other), &options).unwrap();
    let both = vec![demands.clone(), demands.clone()];
    let whole = sweep_points(
        &case.family,
        &points,
        &both,
        &series_options(&options, orders, 8, None),
    )
    .unwrap();
    let chunked = sweep_points(
        &case.family,
        &points,
        &both,
        &series_options(&options, orders, 8, Some(6)),
    )
    .unwrap();
    for (a, b) in whole.iter().zip(&chunked) {
        assert_same(
            a.as_ref().unwrap(),
            b.as_ref().unwrap(),
            "two points, chunks of 6",
        );
    }
    assert_ne!(
        whole[0].as_ref().unwrap().terminals,
        whole[1].as_ref().unwrap().terminals
    );
}

#[test]
fn series_options_are_checked() {
    let case = Case::new(&LA, &[(6, 1, 0x77)]);
    let orders = 4;
    let demands = case.series(orders, false);
    let point = case.point(D0);
    let cache = case.cache();
    let options = SweepOptions {
        learn: true,
        ..case.options(&cache)
    };
    let refused = |options: SweepOptions, demands: &[Demand], what: &str| match sweep(
        &case.family,
        &point,
        demands,
        &options,
    ) {
        Err(SolverError::InvalidInput(message)) => eprintln!("{what}: {message}"),
        other => panic!(
            "{what}: not refused: {:?}",
            other.map(|r| r.terminals.len())
        ),
    };
    let with = |orders: usize, width: usize, chunk: Option<usize>| SweepOptions {
        series: Some(SeriesOptions {
            orders,
            push_block_width: width,
            chunk_orders: chunk,
        }),
        ..options.clone()
    };
    refused(with(0, 64, None), &demands, "no orders");
    refused(with(orders, 0, None), &demands, "push block width zero");
    refused(with(orders, 64, Some(0)), &demands, "chunks of zero orders");
    refused(
        SweepOptions {
            certificate: Some(CertificateOptions::default()),
            ..with(orders, 64, None)
        },
        &demands,
        "a certificate",
    );
    // Null rows have orders 0 and 1, which the first chunk must hold.
    refused(
        SweepOptions {
            nulls: NullRows {
                count: 1,
                ..NullRows::default()
            },
            ..with(orders, 64, Some(1))
        },
        &demands,
        "null rows in chunks of one order",
    );
    refused(
        with(orders, 64, None),
        &demands[..orders - 1],
        "not whole series",
    );
    // Gate P1: no series sweep has checkpoints (a checkpoint holds the pending terms
    // of values, not of series), in chunks or in one.
    let checkpoints = |chunk: Option<usize>| SweepOptions {
        checkpoints: Some(
            std::env::temp_dir().join(format!("tangent-sweep-series-{}", std::process::id())),
        ),
        ..with(orders, 64, chunk)
    };
    refused(checkpoints(Some(2)), &demands, "checkpoints in chunks");
    refused(checkpoints(None), &demands, "checkpoints in one chunk");
    // The defaults: one chunk, 64 orders a push.
    assert_eq!(
        SeriesOptions::new(5),
        SeriesOptions {
            orders: 5,
            push_block_width: 64,
            chunk_orders: None
        }
    );
    // A series sweep that is accepted: the defaults with a width above the orders.
    let accepted = sweep(&case.family, &point, &demands, &with(orders, 1000, None)).unwrap();
    assert_eq!(accepted.terminals.len(), demands.len());
}

/// A series sweep of more orders at the same point extends the one before
/// (`SweepOptions::resume`): the terminals of a sweep of all orders from the start,
/// with only the new orders swept; also with null rows (of the demands, and in every
/// sector), which series sweeps in chunks of at least two orders take as well.
/// Other demands at the same point start at order 0.
#[test]
fn series_sweeps_extend_the_shorter_one_at_the_same_point() {
    let case = Case::new(&LA, &[(14, 2, 0xABCD), (6, 1, 0x77)]);
    let point = case.point(D0);
    let cache = case.cache();
    let variants = [
        ("no null rows", NullRows::default()),
        ("null rows of the demands", NullRows::of_demands(2)),
        (
            "null rows everywhere",
            NullRows {
                count: 2,
                everywhere: true,
                ..NullRows::default()
            },
        ),
    ];
    for (number, (what, nulls)) in variants.into_iter().enumerate() {
        // The structures of this kind of null rows, learned at d0.
        let options = SweepOptions {
            nulls,
            class: format!("resume-{number}-"),
            ..case.options(&cache)
        };
        sweep(&case.family, &point, &case.values(D0), &options).unwrap();
        let fresh = |orders: usize, perturb: bool| {
            sweep(
                &case.family,
                &point,
                &case.series(orders, perturb),
                &series_options(&options, orders, 64, None),
            )
            .unwrap()
        };
        let resume = Arc::new(SeriesResume::new());
        let extending = |orders: usize, perturb: bool| {
            sweep(
                &case.family,
                &point,
                &case.series(orders, perturb),
                &SweepOptions {
                    resume: Some(resume.clone()),
                    ..series_options(&options, orders, 64, None)
                },
            )
            .unwrap()
        };
        let first = extending(8, false);
        assert_same(&fresh(8, false), &first, &format!("{what}: 8 orders"));
        assert_eq!((resume.started(), resume.extended()), (1, 0), "{what}");
        let mut before = 8;
        for orders in [16, 40] {
            let more = extending(orders, false);
            assert_same(
                &fresh(orders, false),
                &more,
                &format!("{what}: {orders} orders extended"),
            );
            // Only the new orders were swept.
            assert!(!more.sectors.is_empty());
            assert!(
                more.sectors.iter().all(|sector| {
                    let series = sector.series.as_ref().unwrap();
                    series.first_order == before && series.orders == orders - before
                }),
                "{what}"
            );
            before = orders;
        }
        assert_eq!((resume.started(), resume.extended()), (1, 2), "{what}");
        // Another demand at the same point (order 1 changed): from order 0.
        let other = extending(48, true);
        assert_same(&fresh(48, true), &other, &format!("{what}: other demands"));
        assert_eq!((resume.started(), resume.extended()), (2, 2), "{what}");
        // In chunks of at least two orders, null rows give the terminals of one chunk.
        let whole = fresh(24, false);
        for chunk in [2, 5, 16] {
            let chunked = sweep(
                &case.family,
                &point,
                &case.series(24, false),
                &series_options(&options, 24, 64, Some(chunk)),
            )
            .unwrap();
            assert_same(&whole, &chunked, &format!("{what}: chunks of {chunk}"));
        }
    }
}

/// Fields made ahead of their level (`SweepOptions::prefetch_fields`) change no
/// terminal and no box: a sweep of values that learns and a series sweep, with and
/// without prefetching, with the fields kept in memory, only encoded (a budget that
/// keeps some), only in files, and nowhere.
#[test]
fn prefetched_fields_give_the_same_sweeps() {
    let case = Case::new(&LA, &[(14, 2, 0xABCD), (6, 1, 0x77)]);
    let point = case.point(D0);
    let orders = 12;
    let demands = case.series(orders, false);
    let dir = std::env::temp_dir().join(format!("tangent-sweep-prefetch-{}", std::process::id()));
    let run = |keep: bool, encoded: usize, files: Option<&str>, prefetch: bool| {
        let fields = files.map(|name| dir.join(name));
        let cache = SweepCache::new(
            &case.family,
            SweepCacheOptions {
                fields,
                keep_fields: keep,
                ..SweepCacheOptions::default()
            },
        )
        .unwrap()
        .with_encoded_field_bytes(encoded);
        let cache = Arc::new(cache);
        let options = SweepOptions {
            workers: 4,
            prefetch_fields: prefetch,
            ..case.options(&cache)
        };
        let values = sweep(&case.family, &point, &case.values(D0), &options).unwrap();
        let series = sweep(
            &case.family,
            &point,
            &demands,
            &series_options(&options, orders, 64, None),
        )
        .unwrap();
        ([digest(&values), digest(&series)], cache.statistics())
    };
    let (reference, _) = run(true, 0, None, false);
    // A budget that keeps about half of the encoded fields.
    let (all, statistics) = run(false, usize::MAX, None, false);
    assert_eq!(all, reference);
    let some = statistics.encoded_field_bytes / 2;
    assert!(some > 0);
    for (keep, encoded, files) in [
        (true, 0, false),
        (false, some, false),
        (false, 0, true),
        (false, 0, false),
    ] {
        for prefetch in [false, true] {
            let name = format!("{keep}-{encoded}-{prefetch}");
            let (found, statistics) = run(keep, encoded, files.then_some(name.as_str()), prefetch);
            let what =
                format!("keep {keep}, encoded {encoded}, files {files}, prefetch {prefetch}");
            assert_eq!(found, reference, "{what}");
            let kept_somewhere = keep || encoded > 0 || files;
            assert_eq!(
                statistics.fields_prefetched > 0,
                prefetch && kept_somewhere,
                "{what}: {statistics:?}"
            );
            if !prefetch {
                assert_eq!(statistics.prefetch_waits, 0, "{what}");
            }
            if encoded > 0 {
                assert!(statistics.encoded_field_bytes <= encoded, "{what}");
                assert!(statistics.fields_from_encoded > 0, "{what}: {statistics:?}");
            }
            // Room to hand fields over: the sectors take those of their jobs.
            assert_eq!(
                statistics.fields_handed > 0,
                prefetch && !keep && encoded > 0,
                "{what}: {statistics:?}"
            );
            assert_eq!(statistics.handed_field_bytes, 0, "{what}");
        }
    }
    // Fields that are files already, with nothing kept in memory: no job reads a file
    // that its sector reads again.
    let (again, statistics) = run(false, 0, Some("false-0-true"), true);
    assert_eq!(again, reference);
    assert_eq!(statistics.fields_prefetched, 0, "{statistics:?}");
    assert!(statistics.fields_from_files > 0, "{statistics:?}");
    // The same files with room to hand fields over: the jobs read them and their
    // sectors take the fields; none is left over.
    let (handed, statistics) = run(false, usize::MAX, Some("false-0-true"), true);
    assert_eq!(handed, reference);
    assert!(statistics.fields_handed > 0, "{statistics:?}");
    assert!(statistics.fields_from_files > 0, "{statistics:?}");
    assert_eq!(statistics.handed_field_bytes, 0, "{statistics:?}");
    std::fs::remove_dir_all(&dir).ok();
}

/// A digest of the terminals and the boxes of a sweep (independent of the order
/// in which its sectors finished).
fn digest(result: &SweepResult) -> u64 {
    let mut key = 0xCBF2_9CE4_8422_2325u64;
    let mut mix = |value: u64| {
        key = (key ^ value).wrapping_mul(0x0000_0100_0000_01B3);
        key ^= key >> 29;
    };
    for terminals in &result.terminals {
        mix(terminals.len() as u64);
        for (powers, value) in terminals {
            for &power in powers {
                mix(power as u64);
            }
            mix(*value);
        }
    }
    let mut boxes: Vec<(Vec<usize>, usize, usize, usize, usize)> = result
        .sectors
        .iter()
        .map(|s| {
            (
                s.lines.clone(),
                s.rank,
                s.columns,
                s.masters,
                s.field_degree,
            )
        })
        .collect();
    boxes.sort();
    for (lines, rank, columns, masters, degree) in boxes {
        for line in lines {
            mix(line as u64);
        }
        for value in [rank, columns, masters, degree] {
            mix(value as u64);
        }
    }
    key
}

/// The digest of [`sweep_of_values`] at RustRed 14460c4e2, before series sweeps
/// existed (the same test function run there).
const VALUES_BEFORE_SERIES: [u64; 2] = [14911907417802074367, 751582089838522973];

/// Two sweeps of values, certified (the default options): of LA at `D0` and of
/// NO at `D1`.
fn sweep_of_values() -> [u64; 2] {
    let run = |family: &PFamily, demands: &[(usize, usize, u64)], d: u64| {
        let case = Case::new(family, demands);
        let cache = case.cache();
        let options = SweepOptions {
            top: case.top.clone(),
            workers: 2,
            cache: Some(cache),
            replay_relations: 400,
            ..SweepOptions::default()
        };
        let result = sweep(&case.family, &case.point(d), &case.values(d), &options).unwrap();
        assert!(result.telescoped);
        digest(&result)
    };
    [
        run(&LA, &[(14, 2, 0xABCD), (6, 1, 0x77)], D0),
        run(&NO, &[(10, 1, 0x1234)], D1),
    ]
}

#[test]
fn the_sweep_of_values_is_unchanged() {
    let found = sweep_of_values();
    eprintln!("sweep of values: digests {found:?}");
    assert_eq!(found, VALUES_BEFORE_SERIES);
    // A series of one order is the sweep of values at its point.
    let case = Case::new(&LA, &[(14, 2, 0xABCD), (6, 1, 0x77)]);
    let cache = case.cache();
    let options = case.options(&cache);
    let values = sweep(&case.family, &case.point(D0), &case.values(D0), &options).unwrap();
    let series = sweep(
        &case.family,
        &case.point(D0),
        &case.series(1, false),
        &series_options(&options, 1, 64, None),
    )
    .unwrap();
    assert_same(&values, &series, "a series of one order");
    assert!(values.sectors.iter().all(|s| s.series.is_none()));
}
