//! `PLibrary::try_reduce_channels` (owner: pbatch1, R1 of the pooled stage d):
//! ONE joint run with a typed outcome and no retry. On the scope 1-3 library
//! with its basis layer: every channel's result equals the reduction of that
//! channel alone (terms, and its own conditions in order with `per_input`),
//! with its echo; a forced decline comes back typed and leaves nothing on the
//! thread; refusals and errors are typed and name their channels; the inputs
//! digest follows its documented bytes.
use rustred::algebra::{Coefficient, ExactAlgebraLimits};
use rustred::family::IntegralKey;
use rustred::propagator::PresentationId;
use rustred::propagator::error::PError;
use rustred::propagator::library::{
    P_INPUTS_DIGEST_VERSION, PChannelDecline, PChannelOutcome, PChannelReplay, PLibrary,
    PReduction, PReductionRequest, PUncoveredPolicy, p_inputs_digest,
};
use rustred::propagator::presentation::{PresentationKind, Slot};
use rustred::reduction::{
    ModularCommon, OrderedSchedulerOptions, OrderedWeightArithmetic, PolynomialOptions,
    ReductionLimits, SampledOptions,
};

pub(super) type Inputs = Vec<(PresentationId, IntegralKey, Coefficient)>;

pub(super) fn library() -> &'static PLibrary {
    super::basis::mapped_three()
}

/// The top presentations with `loops` loops that the sweep supports (their
/// keys reduce through the tables), in library order.
pub(super) fn tops(loops: u8) -> Vec<PresentationId> {
    library()
        .presentations()
        .iter()
        .filter(|p| p.loops == loops && library().sweep_supports(p.id).is_ok())
        .filter(|p| matches!(p.kind, PresentationKind::Top { .. }))
        .map(|p| p.id)
        .collect()
}

/// `(a d + b) / (c d + e)`.
pub(super) fn rational(a: i64, b: i64, c: i64, e: i64) -> Coefficient {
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

/// Two sums of keys of a presentation (dots, numerators, a subsector), with
/// coefficients in Q(d).
pub(super) fn sums(presentation: PresentationId) -> [Inputs; 2] {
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

/// Four channels on two three-loop tops: the sums of each, and one channel
/// with keys of both presentations that shares its keys with another channel.
pub(super) fn four_channels() -> Vec<Inputs> {
    let tops = tops(3);
    assert!(tops.len() >= 2, "{tops:?}");
    let [a0, a1] = sums(tops[0]);
    let [b0, b1] = sums(tops[1]);
    let mut mixed = b0;
    mixed.extend(a1.iter().cloned());
    vec![a0, a1, mixed, b1]
}

pub(super) fn modular_polynomial() -> OrderedWeightArithmetic {
    OrderedWeightArithmetic::ModularPolynomial(
        ModularCommon {
            threads: 1,
            ..Default::default()
        },
        PolynomialOptions::default(),
    )
}

pub(super) fn modular_sampled() -> OrderedWeightArithmetic {
    OrderedWeightArithmetic::ModularSampled(
        ModularCommon {
            threads: 1,
            ..Default::default()
        },
        SampledOptions::default(),
    )
}

/// A channel call's template: the stand-alone request's options, no inputs.
pub(super) fn template(arithmetic: OrderedWeightArithmetic) -> PReductionRequest<'static> {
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

/// The reduction of one channel alone.
pub(super) fn single(inputs: Inputs, arithmetic: OrderedWeightArithmetic) -> PReduction {
    library()
        .reduce(PReductionRequest {
            inputs,
            ..template(arithmetic)
        })
        .unwrap()
}

fn replayed(outcome: PChannelOutcome) -> PChannelReplay {
    match outcome {
        PChannelOutcome::Replayed(replay) => replay,
        PChannelOutcome::Declined { reason } => panic!("declined: {reason}"),
    }
}

/// The library's fixed mix weights of the first `count` channels (its LCG).
fn mix_weights(count: usize) -> Vec<u64> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..count)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) % 1_000_003 + 1
        })
        .collect()
}

/// Every channel's result equals the reduction of that channel alone, in
/// both modular arithmetics: terms, dimension, outside keys and (per input)
/// its own conditions in order; joint conditions without `per_input`. Each
/// result echoes its position and its inputs' digest, and equals what the
/// existing entries return for that channel.
#[test]
fn try_channels_equal_the_single_reductions() {
    let channels = four_channels();
    for arithmetic in [modular_polynomial(), modular_sampled()] {
        let singles: Vec<PReduction> = channels
            .iter()
            .map(|inputs| single(inputs.clone(), arithmetic))
            .collect();
        // At least one channel has conditions of its own, and they differ
        // between channels: the per-input guards are tested, not trivially
        // equal.
        assert!(singles.iter().any(|s| !s.nonzero_conditions.is_empty()));
        let replay = replayed(
            library()
                .try_reduce_channels(channels.clone(), template(arithmetic), true)
                .unwrap(),
        );
        assert_eq!(replay.results.len(), channels.len());
        assert!(replay.union_keys > 0);
        assert!(replay.union_keys <= channels.iter().map(Vec::len).sum::<usize>());
        for (j, ((result, alone), inputs)) in replay
            .results
            .iter()
            .zip(&singles)
            .zip(&channels)
            .enumerate()
        {
            assert_eq!(result.channel, j);
            assert_eq!(result.inputs_digest, p_inputs_digest(inputs));
            assert_eq!(result.reduction.terms, alone.terms, "channel {j}");
            assert_eq!(
                result.reduction.nonzero_conditions, alone.nonzero_conditions,
                "channel {j}"
            );
            assert_eq!(result.reduction.dimension, alone.dimension);
            assert_eq!(result.reduction.outside_certified, alone.outside_certified);
            assert!(result.ops > 0, "channel {j}");
        }
        // The existing per-input entry gives the same results.
        let existing = library()
            .reduce_channels_per_input(channels.clone(), template(arithmetic))
            .unwrap();
        for (result, existing) in replay.results.iter().zip(&existing) {
            assert_eq!(result.reduction.terms, existing.terms);
            assert_eq!(
                result.reduction.nonzero_conditions,
                existing.nonzero_conditions
            );
            assert_eq!(result.reduction.statistics, existing.statistics);
        }
        // Joint guards: the terms are the channels' own, the conditions those
        // of the mixed walk (as `reduce_channels` gives them).
        let joint = replayed(
            library()
                .try_reduce_channels(channels.clone(), template(arithmetic), false)
                .unwrap(),
        );
        let existing = library()
            .reduce_channels(channels.clone(), template(arithmetic))
            .unwrap();
        for (j, ((result, alone), existing)) in joint
            .results
            .iter()
            .zip(&singles)
            .zip(&existing)
            .enumerate()
        {
            assert_eq!(result.channel, j);
            assert_eq!(result.inputs_digest, p_inputs_digest(&channels[j]));
            assert_eq!(result.reduction.terms, alone.terms, "channel {j}");
            assert_eq!(
                result.reduction.nonzero_conditions,
                existing.nonzero_conditions
            );
            assert_eq!(
                result.reduction.nonzero_conditions,
                joint.results[0].reduction.nonzero_conditions
            );
        }
        assert_eq!(joint.guard_seconds, 0.0);
    }
}

/// Two channels that cancel exactly in the mix at one key (channel 1 holds
/// `-lambda_0 / lambda_1` times channel 0's value there): the joint run
/// declines, typed, in both guard modes. Nothing stays on the thread: the
/// next calls on it give the reductions of each channel alone, and the
/// existing entry still retries one by one.
#[test]
fn a_forced_decline_is_typed_and_leaves_no_state() {
    let context = library().coefficient_context();
    let limits = ExactAlgebraLimits::default();
    let top = tops(3)[0];
    let [sum, other] = sums(top);
    let (presentation, key, _) = sum[0].clone();
    let lambdas = mix_weights(2);
    let cancelling = context
        .try_div(
            &context.integer(-(lambdas[0] as i64)),
            &context.integer(lambdas[1] as i64),
            limits,
        )
        .unwrap();
    let channels = vec![
        vec![(presentation, key.clone(), context.one()), sum[1].clone()],
        vec![(presentation, key, cancelling), other[0].clone()],
    ];
    let arithmetic = modular_polynomial();
    for per_input in [true, false] {
        let outcome = library()
            .try_reduce_channels(channels.clone(), template(arithmetic), per_input)
            .unwrap();
        assert_eq!(
            outcome,
            PChannelOutcome::Declined {
                reason: PChannelDecline::MixVanishesAtProbes
            }
        );
        let PChannelOutcome::Declined { reason } = outcome else {
            unreachable!()
        };
        assert_eq!(reason.code(), "mix_vanishes_at_probes");
        // The same thread, at once: a good call is unaffected.
        let good = four_channels();
        let replay = replayed(
            library()
                .try_reduce_channels(good.clone(), template(arithmetic), true)
                .unwrap(),
        );
        for (j, (result, inputs)) in replay.results.iter().zip(&good).enumerate() {
            let alone = single(inputs.clone(), arithmetic);
            assert_eq!(result.reduction.terms, alone.terms, "channel {j}");
            assert_eq!(
                result.reduction.nonzero_conditions,
                alone.nonzero_conditions
            );
            assert_eq!(result.inputs_digest, p_inputs_digest(inputs));
        }
    }
    // The existing entries still reduce such channels one by one.
    let existing = library()
        .reduce_channels_per_input(channels.clone(), template(arithmetic))
        .unwrap();
    for (inputs, existing) in channels.iter().zip(&existing) {
        let alone = single(inputs.clone(), arithmetic);
        assert_eq!(existing.terms, alone.terms);
        assert_eq!(existing.nonzero_conditions, alone.nonzero_conditions);
    }
}

/// Calls the entry refuses before any work; errors that are not declines
/// stay errors (no retry): a channel of another loop count, an unknown
/// presentation, an engine limit met in the walk.
#[test]
fn refusals_and_errors_are_errors() {
    let channels = four_channels();
    let unsupported = |result: Result<PChannelOutcome, PError>| match result {
        Err(PError::Unsupported(text)) => text,
        other => panic!("{other:?}"),
    };
    // One channel, the exact arithmetic, a template with inputs.
    let text = unsupported(library().try_reduce_channels(
        channels[..1].to_vec(),
        template(modular_polynomial()),
        true,
    ));
    assert!(text.contains("fewer than two channels"), "{text}");
    let text = unsupported(library().try_reduce_channels(
        channels.clone(),
        template(OrderedWeightArithmetic::Exact),
        true,
    ));
    assert!(
        text.contains("ModularSampled or ModularPolynomial"),
        "{text}"
    );
    let text = unsupported(library().try_reduce_channels(
        channels.clone(),
        PReductionRequest {
            inputs: channels[0].clone(),
            ..template(modular_polynomial())
        },
        true,
    ));
    assert!(text.contains("the template has inputs"), "{text}");
    // A channel of another loop count, and a channel on a presentation the
    // library does not have.
    let two = library()
        .presentations()
        .iter()
        .find(|p| p.loops == 2 && matches!(p.kind, PresentationKind::Top { .. }))
        .map(|p| p.id)
        .unwrap();
    let [lower, _] = sums(two);
    let mut mixed = channels.clone();
    mixed.insert(1, lower);
    let error = library()
        .try_reduce_channels(mixed, template(modular_polynomial()), true)
        .unwrap_err();
    assert_eq!(error, PError::MixedDimension);
    let mut unknown = channels.clone();
    unknown[2][0].0 = PresentationId(u32::MAX);
    let error = library()
        .try_reduce_channels(unknown, template(modular_polynomial()), true)
        .unwrap_err();
    assert!(
        matches!(&error, PError::Unsupported(text) if text.contains("does not have")),
        "{error}"
    );
    // An engine limit met in the walk (one pending frame): an error, as
    // the single request of a channel meets it; never a decline.
    let limits = ReductionLimits {
        diagnostics_enabled: true,
        max_pending_frames: 1,
        ..ReductionLimits::default()
    };
    let tight = || PReductionRequest {
        limits,
        ..template(modular_sampled())
    };
    let single_error = library()
        .reduce(PReductionRequest {
            inputs: channels[2].clone(),
            ..tight()
        })
        .unwrap_err();
    let error = library()
        .try_reduce_channels(channels.clone(), tight(), true)
        .unwrap_err();
    assert_eq!(
        std::mem::discriminant(&error),
        std::mem::discriminant(&single_error),
        "{error} / {single_error}"
    );
}

/// A permuted channel order permutes the results, echoes included.
#[test]
fn a_permuted_channel_order_permutes_the_results() {
    let channels = four_channels();
    let arithmetic = modular_sampled();
    let forward = replayed(
        library()
            .try_reduce_channels(channels.clone(), template(arithmetic), true)
            .unwrap(),
    );
    let order = [2usize, 0, 3, 1];
    let permuted: Vec<Inputs> = order.iter().map(|&j| channels[j].clone()).collect();
    let backward = replayed(
        library()
            .try_reduce_channels(permuted, template(arithmetic), true)
            .unwrap(),
    );
    for (position, &j) in order.iter().enumerate() {
        let (moved, original) = (&backward.results[position], &forward.results[j]);
        assert_eq!(moved.channel, position);
        assert_eq!(moved.inputs_digest, original.inputs_digest);
        assert_eq!(moved.reduction.terms, original.reduction.terms);
        assert_eq!(
            moved.reduction.nonzero_conditions,
            original.reduction.nonzero_conditions
        );
    }
}

/// The inputs digest is the blake3 of the bytes its documentation states:
/// recomputed here from those words, and sensitive to order and value.
#[test]
fn the_inputs_digest_follows_its_documented_bytes() {
    let [inputs, _] = sums(tops(3)[0]);
    let mut bytes = Vec::new();
    bytes.extend_from_slice(P_INPUTS_DIGEST_VERSION.as_bytes());
    bytes.push(b'\n');
    bytes.extend_from_slice(&(inputs.len() as u64).to_le_bytes());
    for (presentation, key, coefficient) in &inputs {
        bytes.extend_from_slice(&presentation.0.to_le_bytes());
        bytes.extend_from_slice(&(key.powers().len() as u32).to_le_bytes());
        for power in key.powers() {
            bytes.extend_from_slice(&power.to_le_bytes());
        }
        for polynomial in [&coefficient.numerator, &coefficient.denominator] {
            bytes.extend_from_slice(&(polynomial.nvars() as u32).to_le_bytes());
            bytes.extend_from_slice(&(polynomial.coefficients.len() as u64).to_le_bytes());
            for exponent in &polynomial.exponents {
                bytes.extend_from_slice(&exponent.to_le_bytes());
            }
            for integer in &polynomial.coefficients {
                let text = integer.to_string();
                bytes.extend_from_slice(&(text.len() as u32).to_le_bytes());
                bytes.extend_from_slice(text.as_bytes());
            }
        }
    }
    let digest = p_inputs_digest(&inputs);
    assert_eq!(digest.0, *blake3::hash(&bytes).as_bytes());
    assert_eq!(digest.to_hex().len(), 64);
    let mut swapped = inputs.clone();
    swapped.swap(0, 1);
    assert_ne!(p_inputs_digest(&swapped), digest);
    let mut changed = inputs.clone();
    changed[0].2 = rational(1, -3, 2, -5);
    assert_ne!(p_inputs_digest(&changed), digest);
    assert_ne!(p_inputs_digest(&inputs[..1]), digest);
}
