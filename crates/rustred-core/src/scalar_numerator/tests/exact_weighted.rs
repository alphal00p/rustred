//! End-to-end exact coefficient arithmetic and original-pole controls.
use super::*;
use crate::scalar_numerator::weighted::polynomial::testing::observed;

fn compare(
    service: &FamilyScalarNumeratorService<'_>,
    numerator: &Atom,
    base: &IntegralKey,
    mass: &Atom,
) -> WeightedScalarNumeratorLowering {
    let (fast, _, _, _, exact) = observed(false, || service.lower_weighted(numerator, base, mass));
    assert_eq!(
        exact, 1,
        "the candidate must exercise exact coefficient arithmetic"
    );
    let fast = fast.unwrap();
    let reference = observed(true, || service.lower_weighted(numerator, base, mass))
        .0
        .unwrap();
    assert_exact_weights(&fast, &reference);
    assert_exact_guards(
        &fast,
        &reference,
        &service.input_nonzero_conditions(numerator, mass).unwrap(),
    );
    // Every original domain condition must survive even if its denominator
    // cancels. Canonicalization may add differently represented redundant
    // product-denominator guards, so compare originals independently.
    for guard in service.input_nonzero_conditions(numerator, mass).unwrap() {
        assert!(fast.nonzero_conditions().contains(&guard));
        assert!(reference.nonzero_conditions().contains(&guard));
    }
    fast
}

/// Exact rational canonicalization can redistribute scalar rational content
/// between a native coefficient and its spectator. Compare the full weight;
/// integral order, multiplicity and mass bookkeeping must still be identical.
pub(super) fn assert_exact_weights(
    left: &WeightedScalarNumeratorLowering,
    right: &WeightedScalarNumeratorLowering,
) {
    assert_eq!(left.family_fingerprint(), right.family_fingerprint());
    assert_eq!(left.terms().len(), right.terms().len());
    for (left, right) in left.terms().iter().zip(right.terms()) {
        assert_eq!(left.integral(), right.integral());
        assert_eq!(
            left.common_mass_squared_power(),
            right.common_mass_squared_power()
        );
        let left = left.coefficient().to_expression() * left.scalar_spectator();
        let right = right.coefficient().to_expression() * right.scalar_spectator();
        assert!((left - right).together().is_zero());
    }
}

/// Product denominators, repeated factors and opposite signs describe the
/// same excluded points. Compare their square-free polynomials exactly, while
/// still requiring every original unsimplified input guard to be retained.
pub(super) fn assert_exact_guards(
    left: &WeightedScalarNumeratorLowering,
    right: &WeightedScalarNumeratorLowering,
    original: &[Atom],
) {
    use std::sync::LazyLock;
    use symbolica::{domains::algebraic::AlgebraicExtension, poly::factor::Factorize, prelude::Q};
    static FIELD: LazyLock<AlgebraicExtension<Q>> =
        LazyLock::new(|| AlgebraicExtension::complex(Q));
    for guard in original {
        assert!(left.nonzero_conditions().contains(guard));
        assert!(right.nonzero_conditions().contains(guard));
    }
    let radical = |conditions: &[Atom]| {
        let mut product = Atom::one()
            .to_rational_polynomial::<_, _, u32>(&*FIELD, &*FIELD, None)
            .numerator;
        for guard in conditions {
            let guard = guard.to_rational_polynomial::<_, _, u32>(&*FIELD, &*FIELD, None);
            // Do not multiply rational guards before this step: a guard and
            // its inverse must not cancel their shared excluded points.
            product = &product * &guard.numerator;
            product = &product * &guard.denominator;
        }
        assert!(!product.is_zero());
        product
            .square_free_factorization()
            .into_iter()
            .fold(product.one(), |result, (factor, _)| result * &factor)
            .make_monic()
            .to_expression()
    };
    let quotient =
        (radical(left.nonzero_conditions()) / radical(right.nonzero_conditions())).together();
    assert!(
        matches!(quotient.as_view(), symbolica::atom::AtomView::Num(_)) && !quotient.is_zero(),
        "nonzero domains differ: {}",
        quotient
    );
}

#[test]
fn exact_weighted_gaussian_dimension_and_mass_match_full_generic_path() {
    let artifact = derive_one_loop_unit_mass_tadpole().unwrap();
    let head = dot_head();
    let k = symbol("exact_weighted_k").to_atom();
    let square = dot(head, k.clone(), k.clone());
    let service =
        FamilyScalarNumeratorService::try_new(artifact.family(), head, vec![k], Default::default())
            .unwrap();
    let d = artifact
        .coefficient_context()
        .parameter("d")
        .unwrap()
        .to_expression();
    // Match the production R* auxiliary mass, including its Scalar metadata.
    let mass = symbolica::symbol!("rustred_test::exact_weighted_scalar_mass"; Scalar).to_atom();
    let pole = &d - 3;
    let numerator = (&square - &mass).pow(4) * ((Atom::num(2) + Atom::i()) * (&d + 1) / &pole);
    let result = compare(
        &service,
        &numerator,
        &IntegralKey::try_new([3]).unwrap(),
        &mass,
    );
    assert_eq!(result.terms().len(), 1);
    assert_eq!(result.terms()[0].integral().powers(), [-1]);
    assert!(result.nonzero_conditions().contains(&pole));
}

#[test]
fn exact_zero_cancels_before_integral_key_underflow_and_preserves_poles() {
    let artifact = derive_one_loop_unit_mass_tadpole().unwrap();
    let head = dot_head();
    let k = symbol("exact_zero_underflow_k").to_atom();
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
    let vanishing = (&d.pow(2) - 1) / &pole - &d - 1;
    let numerator = &square * Atom::i() * vanishing;
    let base = IntegralKey::try_new([i64::MIN]).unwrap();
    let result = compare(&service, &numerator, &base, &Atom::one());
    assert!(result.is_zero());
    assert!(result.nonzero_conditions().contains(&pole));
    // A surviving term must still use the original checked power subtraction.
    let surviving = &square * Atom::i() / &pole;
    let error = service
        .lower_weighted(&surviving, &base, &Atom::one())
        .unwrap_err();
    assert!(matches!(
        error,
        ScalarNumeratorError::IntegralPowerUnderflow { .. }
    ));
}

#[test]
fn exact_weighted_cancellation_retains_spectator_and_mass_poles() {
    let artifact = derive_one_loop_unit_mass_tadpole().unwrap();
    let head = dot_head();
    let k = symbol("exact_cancelled_spectator_k").to_atom();
    let square = dot(head, k.clone(), k.clone());
    let service =
        FamilyScalarNumeratorService::try_new(artifact.family(), head, vec![k], Default::default())
            .unwrap();
    let s = symbol("exact_cancelled_spectator").to_atom();
    let mass = symbol("exact_cancelled_spectator_mass").to_atom();
    let pole = &s - 1;
    let coefficient = (Atom::i() * (&s.pow(2) - 1) / &pole) - Atom::i() * (&s + 1);
    let numerator = (&square - &mass).pow(2) * coefficient;
    let result = compare(
        &service,
        &numerator,
        &IntegralKey::try_new([1]).unwrap(),
        &mass,
    );
    assert!(result.is_zero());
    assert!(result.nonzero_conditions().contains(&pole));
    assert!(result.nonzero_conditions().contains(&mass));
}
