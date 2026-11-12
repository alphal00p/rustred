//! Production captured tensor spectators, followed by the unchanged finalizer.
use super::*;
use crate::scalar_numerator::weighted::polynomial::testing::{observed, opaque_calls};

fn compare(
    service: &FamilyScalarNumeratorService<'_>,
    numerator: &Atom,
    base: &IntegralKey,
    mass: &Atom,
) -> WeightedScalarNumeratorLowering {
    let ((fast, opaque), rational, generic, grouped, exact) = observed(false, || {
        let result = service.lower_weighted(numerator, base, mass);
        (result, opaque_calls())
    });
    assert_eq!(
        (rational, generic, grouped, exact, opaque),
        (0, 0, 0, 0, 1),
        "the candidate must exercise the distinct opaque coefficient lane"
    );
    assert_eq!(
        opaque_calls(),
        0,
        "the counter must be restored after the scope"
    );
    let fast = fast.unwrap();
    let ((reference, forced_opaque), ..) = observed(true, || {
        let result = service.lower_weighted(numerator, base, mass);
        (result, opaque_calls())
    });
    assert_eq!(forced_opaque, 0);
    let reference = reference.unwrap();
    super::exact_weighted::assert_exact_weights(&fast, &reference);
    super::exact_weighted::assert_exact_guards(
        &fast,
        &reference,
        &service.input_nonzero_conditions(numerator, mass).unwrap(),
    );
    fast
}

#[test]
fn opaque_real_captured_one_loop_tensor_input_matches_forced_generic() {
    // Verbatim case0 from the selected64 pilot. Canonical strings retain
    // actual symbol metadata, unlike the earlier synthetic plain-head tests.
    let numerator = Atom::parse(
        include_str!("captured-one-loop-numerator.expr"),
        "rustred_opaque_captured",
        Default::default(),
    )
    .unwrap();
    let mass = Atom::parse(
        include_str!("captured-one-loop-mass.expr"),
        "rustred_opaque_captured",
        Default::default(),
    )
    .unwrap();
    let coordinate = Atom::parse(
        "vakint::{symmetric,linear}::dot(vakint::{spenso::tensor,spenso::rank1}::k(1),vakint::{spenso::tensor,spenso::rank1}::k(1))",
        "rustred_opaque_captured", Default::default()).unwrap();
    let symbolica::atom::AtomView::Fun(dot) = coordinate.as_view() else {
        panic!("dot fixture")
    };
    let head = dot.get_symbol();
    assert!(head.is_symmetric() && head.is_linear());
    let k = dot.get(0).to_owned();
    assert!(!k.get_symbol().unwrap().get_tags().is_empty());
    let mut tensor_calls = 0;
    let mut arithmetic_labels = 0;
    numerator.as_view().visitor(&mut |view| {
        if let symbolica::atom::AtomView::Fun(function) = view {
            if !function.get_symbol().get_tags().is_empty() {
                tensor_calls += 1;
            }
            if function.iter().any(|arg| {
                matches!(
                    arg,
                    symbolica::atom::AtomView::Add(_) | symbolica::atom::AtomView::Mul(_)
                )
            }) {
                arithmetic_labels += 1;
            }
        }
        true
    });
    assert!(tensor_calls > 0 && arithmetic_labels > 0);
    let artifact = derive_one_loop_unit_mass_tadpole().unwrap();
    let service =
        FamilyScalarNumeratorService::try_new(artifact.family(), head, vec![k], Default::default())
            .unwrap();
    // The capture omitted the native base key. Select a valid control key;
    // this fixture tests the captured numerator/mass and coefficient path.
    let result = compare(
        &service,
        &numerator,
        &IntegralKey::try_new([5]).unwrap(),
        &mass,
    );
    assert_eq!(result.terms().len(), 3);
    assert_eq!(
        result
            .terms()
            .iter()
            .map(|term| term.integral().powers()[0])
            .collect::<Vec<_>>(),
        vec![3, 4, 5]
    );
}

#[test]
fn opaque_rational_identity_is_removed_before_integral_key_underflow() {
    let artifact = derive_one_loop_unit_mass_tadpole().unwrap();
    let head = dot_head();
    let k = symbol("opaque_identity_k").to_atom();
    let square = dot(head, k.clone(), k.clone());
    let service =
        FamilyScalarNumeratorService::try_new(artifact.family(), head, vec![k], Default::default())
            .unwrap();
    let d = artifact
        .coefficient_context()
        .parameter("d")
        .unwrap()
        .to_expression();
    let function = SymbolBuilder::new(
        NamespacedSymbol::try_parse("rustred_scalar_numerator_tests::opaque_identity_f").unwrap(),
    )
    .with_tags(["spenso::tensor"])
    .build()
    .unwrap();
    let spectator = FunctionBuilder::new(function).add_arg(&d + 1).finish();
    let pole = &d - 1;
    let identity = (d.pow(2) - 1) / &pole - (&d + 1);
    assert!(
        !identity.is_zero(),
        "input must retain a nonliteral rational zero"
    );
    let numerator = &square * spectator * identity;
    let base = IntegralKey::try_new([i64::MIN]).unwrap();
    let result = compare(&service, &numerator, &base, &Atom::one());
    assert!(result.is_zero());
    assert!(result.nonzero_conditions().contains(&pole));
    // A surviving opaque coefficient still triggers the checked subtraction.
    let nonzero = FunctionBuilder::new(function).add_arg(&d + 1).finish();
    let error = service
        .lower_weighted(&(&square * nonzero), &base, &Atom::one())
        .unwrap_err();
    assert!(matches!(
        error,
        ScalarNumeratorError::IntegralPowerUnderflow { .. }
    ));
}

#[test]
fn opaque_old_finalizer_preserves_original_rational_poles() {
    let artifact = derive_one_loop_unit_mass_tadpole().unwrap();
    let head = dot_head();
    let k = symbol("opaque_poles_k").to_atom();
    let square = dot(head, k.clone(), k.clone());
    let service =
        FamilyScalarNumeratorService::try_new(artifact.family(), head, vec![k], Default::default())
            .unwrap();
    let d = artifact
        .coefficient_context()
        .parameter("d")
        .unwrap()
        .to_expression();
    let pole = &d - 1;
    let tensor = SymbolBuilder::new(
        NamespacedSymbol::try_parse("rustred_scalar_numerator_tests::opaque_metric").unwrap(),
    )
    .with_attributes(&[SymbolAttribute::Symmetric])
    .with_tags(["spenso::tensor"])
    .build()
    .unwrap();
    let spectator = FunctionBuilder::new(tensor)
        .add_arg(&d + 2)
        .add_arg(1)
        .finish();
    let numerator = (&square - 1).pow(2) * spectator * Atom::i() * (d.pow(2) - 1) / &pole;
    let result = compare(
        &service,
        &numerator,
        &IntegralKey::try_new([3]).unwrap(),
        &Atom::one(),
    );
    assert_eq!(result.terms().len(), 1);
    assert!(result.nonzero_conditions().contains(&pole));
}

#[test]
fn opaque_captured_tensor_input_with_msbar_pi_factor_matches_generic() {
    // Reuse the admitted production tensor fixture and add the exact pi^-2
    // factor observed in graph17's current generic captures 01 and 03.
    // This is a rescaled fixture, not a claimed replay of those whole inputs.
    let numerator = Atom::parse(
        include_str!("captured-one-loop-numerator.expr"),
        "rustred_opaque_captured",
        Default::default(),
    )
    .unwrap()
        / Atom::var(Symbol::PI).pow(2);
    let mass = Atom::parse(
        include_str!("captured-one-loop-mass.expr"),
        "rustred_opaque_captured",
        Default::default(),
    )
    .unwrap();
    let coordinate = Atom::parse(
        "vakint::{symmetric,linear}::dot(vakint::{spenso::tensor,spenso::rank1}::k(1),vakint::{spenso::tensor,spenso::rank1}::k(1))",
        "rustred_opaque_captured", Default::default()).unwrap();
    let symbolica::atom::AtomView::Fun(dot) = coordinate.as_view() else {
        panic!("dot fixture")
    };
    let artifact = derive_one_loop_unit_mass_tadpole().unwrap();
    let service = FamilyScalarNumeratorService::try_new(
        artifact.family(),
        dot.get_symbol(),
        vec![dot.get(0).to_owned()],
        Default::default(),
    )
    .unwrap();
    // As in the original fixture, this valid control key is selected because
    // the recorded payload does not contain the original native integral key.
    compare(
        &service,
        &numerator,
        &IntegralKey::try_new([5]).unwrap(),
        &mass,
    );
}

#[test]
fn opaque_repeated_denominators_preserve_coordinate_mapping_and_poles() {
    let artifact = derive_one_loop_unit_mass_tadpole().unwrap();
    let head = dot_head();
    let k = symbol("opaque_repeated_denominator_k").to_atom();
    let square = dot(head, k.clone(), k.clone());
    let service =
        FamilyScalarNumeratorService::try_new(artifact.family(), head, vec![k], Default::default())
            .unwrap();
    let d = artifact
        .coefficient_context()
        .parameter("d")
        .unwrap()
        .to_expression();
    let mass = symbol("opaque_repeated_denominator_mass").to_atom();
    let denominator = d.pow(3) + d.pow(2) - &d * 2;
    let tensor = SymbolBuilder::new(
        NamespacedSymbol::try_parse(
            "rustred_scalar_numerator_tests::opaque_repeated_denominator_f",
        )
        .unwrap(),
    )
    .with_tags(["spenso::tensor"])
    .build()
    .unwrap();
    let mut numerator = Atom::Zero;
    for index in 1..=16 {
        // The dimension term prevents the separate homogeneous-Q grouping
        // lane from taking this fixture before opaque rational collection.
        numerator += (&square + &mass * index + &d).pow(2)
            * FunctionBuilder::new(tensor).add_arg(index).finish()
            / &denominator;
    }
    let result = compare(
        &service,
        &numerator,
        &IntegralKey::try_new([4]).unwrap(),
        &mass,
    );
    assert!(result.nonzero_conditions().contains(&denominator));
    assert_eq!(
        result
            .terms()
            .iter()
            .map(|term| term.integral().powers()[0])
            .collect::<Vec<_>>(),
        vec![2, 3, 4]
    );

    // Cancellation is still settled before checked key subtraction, with the
    // original denominator retained even when the whole coefficient vanishes.
    let spectator = FunctionBuilder::new(tensor).add_arg(1).finish();
    let identity = (&d + 1).pow(2) / &denominator - (d.pow(2) + &d * 2 + 1) / &denominator;
    assert!(!identity.is_zero());
    let zero = compare(
        &service,
        &(&square * spectator * identity),
        &IntegralKey::try_new([i64::MIN]).unwrap(),
        &mass,
    );
    assert!(zero.is_zero());
    assert!(zero.nonzero_conditions().contains(&denominator));
}
