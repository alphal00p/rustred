//! Reference rows of the existing channel entries (owner: pbatch1): an
//! ignored test that prints one line per result of `reduce_channels`,
//! `reduce_channels_per_input` (replayed and retried one by one) and the
//! grouped terminal sweep on fixed inputs, with blake3 digests of each
//! result's fields. It uses only entries that exist before R1
//! (`try_reduce_channels`), so the same file runs on both revisions and the
//! two outputs compare line by line:
//!
//! `PBATCH1_ROWS=<file> cargo test --release -p rustred-app --test p_library_app channels_reference -- --ignored --test-threads 1`
use std::fmt::Write as _;

use rustred::algebra::{Coefficient, ExactAlgebraLimits};
use rustred::family::IntegralKey;
use rustred::propagator::PresentationId;
use rustred::propagator::library::{PLibrary, PReduction, PReductionRequest, PUncoveredPolicy};
use rustred::propagator::presentation::{PresentationKind, Slot};
use rustred::propagator::sweep::PTerminalOptions;
use rustred::reduction::{
    ModularCommon, OrderedSchedulerOptions, OrderedWeightArithmetic, PolynomialOptions,
    ReductionLimits, SampledOptions,
};

type Inputs = Vec<(PresentationId, IntegralKey, Coefficient)>;

fn library() -> &'static PLibrary {
    super::basis::mapped_three()
}

fn tops(loops: u8) -> Vec<PresentationId> {
    library()
        .presentations()
        .iter()
        .filter(|p| p.loops == loops && library().sweep_supports(p.id).is_ok())
        .filter(|p| matches!(p.kind, PresentationKind::Top { .. }))
        .map(|p| p.id)
        .collect()
}

/// `(a d + b) / (c d + e)`.
fn rational(a: i64, b: i64, c: i64, e: i64) -> Coefficient {
    let context = library().coefficient_context();
    let limits = ExactAlgebraLimits::default();
    let d = context.parameter("d").unwrap();
    let linear = |a: i64, b: i64| {
        let product = context.try_mul(&context.integer(a), &d, limits).unwrap();
        context
            .try_add(&product, &context.integer(b), limits)
            .unwrap()
    };
    context
        .try_div(&linear(a, b), &linear(c, e), limits)
        .unwrap()
}

fn sums(presentation: PresentationId) -> [Inputs; 2] {
    let slots = &library().presentation(presentation).slots;
    let lines: Vec<usize> = (0..slots.len())
        .filter(|&slot| matches!(slots[slot], Slot::Line(_)))
        .collect();
    let key = |dots: &[(usize, i64)], missing: &[usize], numerators: &[(usize, i64)]| {
        let mut powers = vec![0i64; slots.len()];
        for &line in &lines {
            powers[line] = 1;
        }
        for &(line, power) in dots {
            powers[lines[line]] = power;
        }
        for &line in missing {
            powers[lines[line]] = 0;
        }
        for &(slot, power) in numerators {
            powers[slot] = -power;
        }
        IntegralKey::try_new(powers).unwrap()
    };
    let isp = slots.len() - 1;
    [
        vec![
            (
                presentation,
                key(&[(0, 2)], &[], &[(isp, 1)]),
                rational(1, -3, 2, -7),
            ),
            (
                presentation,
                key(&[], &[], &[(isp, 2)]),
                rational(0, 1, 0, 1),
            ),
            (
                presentation,
                key(&[(2, 2)], &[1], &[(lines[1], 1)]),
                rational(2, 1, 1, -4),
            ),
        ],
        vec![
            (
                presentation,
                key(&[], &[], &[(isp, 1)]),
                rational(1, 0, 0, 1),
            ),
            (
                presentation,
                key(&[(3, 2)], &[], &[]),
                rational(0, -5, 1, -6),
            ),
        ],
    ]
}

fn arithmetics() -> [(&'static str, OrderedWeightArithmetic); 3] {
    let common = ModularCommon {
        threads: 1,
        ..Default::default()
    };
    [
        (
            "polynomial",
            OrderedWeightArithmetic::ModularPolynomial(common, PolynomialOptions::default()),
        ),
        (
            "sampled",
            OrderedWeightArithmetic::ModularSampled(common, SampledOptions::default()),
        ),
        ("exact", OrderedWeightArithmetic::Exact),
    ]
}

fn template(arithmetic: OrderedWeightArithmetic) -> PReductionRequest<'static> {
    PReductionRequest {
        inputs: Vec::new(),
        arithmetic,
        scheduler: OrderedSchedulerOptions::default(),
        step_cache: None,
        uncovered: PUncoveredPolicy::Reject,
        onto_masters: true,
        limits: ReductionLimits::default(),
        inspector: None,
    }
}

fn digest(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex()[..16].to_owned()
}

/// One line per result: terms, conditions (in order), dimension, outside
/// keys, work statistics, relation-cache figures.
fn rows(out: &mut String, case: &str, results: &[PReduction]) {
    for (j, r) in results.iter().enumerate() {
        let _ = writeln!(
            out,
            "{case} ch{j} terms {} {} conds {} {} dim {} outside {} stats {} cache {}",
            r.terms.len(),
            digest(&format!("{:?}", r.terms)),
            r.nonzero_conditions.len(),
            digest(&format!("{:?}", r.nonzero_conditions)),
            r.dimension,
            digest(&format!("{:?}", r.outside_certified)),
            digest(&format!("{:?}", r.statistics)),
            digest(&format!("{:?}", r.relation_cache)),
        );
    }
}

#[test]
#[ignore = "reference rows for the R1 identity check (pbatch1); run by hand at two revisions"]
fn channels_reference() {
    let tops = tops(3);
    assert!(tops.len() >= 2, "{tops:?}");
    let [a0, a1] = sums(tops[0]);
    let [b0, b1] = sums(tops[1]);
    let mut mixed = b0.clone();
    mixed.extend(a1.iter().cloned());
    let four = vec![a0.clone(), a1.clone(), mixed, b1];
    // Two channels that cancel exactly in the mix at one key: the existing
    // entries retry them one by one.
    let context = library().coefficient_context();
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut lambda = || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) % 1_000_003 + 1
    };
    let (l0, l1) = (lambda(), lambda());
    let cancelling = context
        .try_div(
            &context.integer(-(l0 as i64)),
            &context.integer(l1 as i64),
            ExactAlgebraLimits::default(),
        )
        .unwrap();
    let (presentation, key, _) = a0[0].clone();
    let pair = vec![
        vec![(presentation, key.clone(), context.one()), a0[1].clone()],
        vec![(presentation, key, cancelling), a1[0].clone()],
    ];
    let mut out = String::new();
    for (name, arithmetic) in arithmetics() {
        for (set, channels) in [("four", &four), ("pair", &pair)] {
            let joint = library()
                .reduce_channels(channels.clone(), template(arithmetic))
                .unwrap();
            rows(&mut out, &format!("{name} {set} joint"), &joint);
            let own = library()
                .reduce_channels_per_input(channels.clone(), template(arithmetic))
                .unwrap();
            rows(&mut out, &format!("{name} {set} per_input"), &own);
        }
    }
    // The grouped terminal sweep (per-input channel requests inside).
    let keys: Vec<IntegralKey> = [a0, a1]
        .into_iter()
        .flatten()
        .map(|(_, key, _)| key)
        .collect();
    for group in [2, keys.len()] {
        let options = PTerminalOptions {
            workers: 1,
            directory: None,
            memory_gb: Some(1.0),
            trust_identity: true,
            threads: 1,
            replay_points: 0,
            replay_memory_gb: None,
            group,
        };
        let swept = library()
            .sweep_terminals_with(tops[0], &keys, &options)
            .unwrap();
        rows(&mut out, &format!("terminals group{group}"), &swept);
    }
    match std::env::var_os("PBATCH1_ROWS") {
        Some(path) => std::fs::write(path, &out).unwrap(),
        None => print!("{out}"),
    }
}
