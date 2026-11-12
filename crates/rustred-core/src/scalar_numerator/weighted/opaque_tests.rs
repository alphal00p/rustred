use super::*;
use symbolica::atom::{
    EvaluationInfo, FunctionBuilder, NamespacedSymbol, SymbolAttribute, SymbolBuilder,
};

fn builder(name: &str) -> SymbolBuilder {
    SymbolBuilder::new(
        NamespacedSymbol::try_parse(format!("weighted_opaque_test::{name}")).unwrap(),
    )
}
fn symbol(name: &str) -> Symbol {
    builder(name).build().unwrap()
}
fn call(head: Symbol, args: &[Atom]) -> Atom {
    FunctionBuilder::new(head).add_args(args).finish()
}
fn prepared() -> PreparedScalarProducts {
    let x = symbol("x");
    let y = symbol("y");
    PreparedScalarProducts {
        dot_head: symbol("coordinate_head"),
        loop_momenta: vec![Atom::var(symbol("k"))],
        external_momenta: Vec::new(),
        scalar_products: vec![Atom::var(x), Atom::var(y)],
        scalar_product_variables: Arc::new(vec![PolyVariable::Symbol(x), PolyVariable::Symbol(y)]),
        limits: Default::default(),
    }
}

#[test]
fn opaque_whole_tensor_calls_preserve_maps_and_generic_coefficients() {
    let p = prepared();
    let head = builder("tensor")
        .with_attributes(&[SymbolAttribute::Symmetric])
        .with_tags(["spenso::tensor"])
        .build()
        .unwrap();
    let d = Atom::var(symbol("d"));
    let first = call(head, &[&d + 1, Atom::num(3)]);
    let second = call(head, &[&d - 1, Atom::num(4)]);
    let expression =
        (&p.scalar_products[0] + &first) * (&p.scalar_products[1] - &second) * Atom::i() / (&d - 2);
    assert!(collect(&p, &expression).is_none());
    let actual = collect_opaque(&p, &expression).expect("tensor function must use formal lane");
    let reference = expression.to_polynomial_in_vars::<u32>(p.scalar_product_variables.clone());
    assert_eq!(actual.variables(), &p.scalar_product_variables);
    assert_eq!(actual.nterms(), reference.nterms());
    for (a, b) in actual.into_iter().zip(&reference) {
        assert_eq!(a.exponents, b.exponents);
        assert!((a.coefficient - b.coefficient).together().is_zero());
    }
    // Only whole calls enter the coefficient map. Their dimension arguments
    // do not become outer denominator coordinates.
    let mut admission: Admission<'_> = Admission {
        prepared: &p,
        heads: BTreeMap::new(),
        variables: Vec::new(),
        visited: 0,
        policy: CoefficientPolicy::RationalOpaque,
        opaque_heads: BTreeMap::new(),
    };
    admission.build(first.as_view(), 0).unwrap();
    assert_eq!(
        admission.variables,
        vec![PolyVariable::Function(head, first)]
    );
}

#[test]
fn opaque_filter_preserves_generic_policy_for_distinct_arithmetic_labels() {
    let p = prepared();
    let d = Atom::var(symbol("identity_d"));
    let head = symbol("identity_f");
    let first = call(head, &[d.pow(2) - 1]);
    let second = call(head, &[(&d - 1) * (&d + 1)]);
    assert_ne!(
        first, second,
        "the fixture must retain distinct formal labels"
    );
    let identity = &first - &second;
    assert!(!identity.is_zero());
    let expression = &p.scalar_products[0] * identity;
    let reference = expression.to_polynomial_in_vars::<u32>(p.scalar_product_variables.clone());
    // The current generic zero tester samples distinct whole calls independently.
    // Preserve that policy instead of claiming an additional argument identity.
    assert!(!reference.is_zero());
    let opaque = collect_opaque(&p, &expression).unwrap();
    assert_eq!(opaque.nterms(), reference.nterms());
    for (actual, expected) in opaque.into_iter().zip(&reference) {
        assert_eq!(actual.exponents, expected.exponents);
        assert!(
            (actual.coefficient - expected.coefficient)
                .together()
                .is_zero()
        );
    }
}

#[test]
fn opaque_scanner_rejects_hidden_coordinates_loop_labels_and_floats() {
    let p = prepared();
    let head = builder("hidden")
        .with_tags(["spenso::tensor"])
        .build()
        .unwrap();
    for forbidden in [
        p.scalar_products[0].clone(),
        p.loop_momenta[0].clone(),
        Atom::num(0.125_f64),
    ] {
        let nested = call(head, &[call(head, &[forbidden]) + 1]);
        assert!(collect_opaque(&p, &nested).is_none());
    }
}

#[test]
fn opaque_scanner_rejects_nested_callbacks_and_evaluation_hooks() {
    let p = prepared();
    let outer = builder("outer")
        .with_tags(["spenso::tensor"])
        .build()
        .unwrap();
    let callback = builder("callback")
        .with_normalization_function(|_, _| {})
        .build()
        .unwrap();
    let evaluator = builder("evaluator")
        .with_evaluation_info(EvaluationInfo::new())
        .build()
        .unwrap();
    let series = builder("series")
        .with_series_function(|_| None)
        .build()
        .unwrap();
    for head in [callback, evaluator, series] {
        let nested = call(outer, &[call(head, &[Atom::num(7)]) + 1]);
        assert!(collect_opaque(&p, &nested).is_none());
    }
    let builtin = symbolica::parse!("sin(weighted_opaque_test::a)");
    assert!(collect_opaque(&p, &call(outer, &[builtin])).is_none());
}

#[test]
fn opaque_map_guard_rejects_an_auto_added_coefficient_variable() {
    let p = prepared();
    let field = CoefficientField::new(GAUSSIAN.clone());
    let mut collector = Collector {
        prototype: Polynomial::new(&field, None, p.scalar_product_variables.clone()),
        coefficient_variables: Arc::new(Vec::new()),
        scalar_cache: HashMap::new(),
        pair_work: 0,
    };
    let foreign = call(symbol("foreign"), &[Atom::num(1)]);
    assert!(
        collector.scalar(&foreign).is_none(),
        "auto-added variable must not bypass map admission"
    );
}

#[test]
fn opaque_map_guard_rejects_coordinate_aliases_and_diagnostics_stay_generic() {
    let mut p = prepared();
    let expression = call(symbol("labeled"), &[Atom::var(symbol("d")) + 1]);
    p.scalar_product_variables = Arc::new(vec![PolyVariable::Symbol(symbol("wrong"))]);
    assert!(collect_opaque(&p, &expression).is_none());
    let mut p = prepared();
    p.limits.exact_algebra.diagnostics_enabled = true;
    assert!(collect_opaque(&p, &expression).is_none());
}

#[test]
fn opaque_pi_variable_keeps_the_generic_coefficient_policy() {
    let p = prepared();
    let pi = Atom::var(Symbol::PI);
    let head = builder("pi_tensor")
        .with_tags(["spenso::tensor"])
        .build()
        .unwrap();
    let tensor = call(head, std::slice::from_ref(&pi));
    for expression in [
        (&p.scalar_products[0] + &pi) * (&p.scalar_products[1] - &pi) / pi.pow(2),
        (&p.scalar_products[0] + &tensor) * Atom::i() / pi.pow(2),
    ] {
        assert!(collect(&p, &expression).is_none());
        let actual = collect_opaque(&p, &expression).unwrap();
        let expected = expression.to_polynomial_in_vars::<u32>(p.scalar_product_variables.clone());
        assert_eq!(actual.variables(), &p.scalar_product_variables);
        assert_eq!(actual.nterms(), expected.nterms());
        assert!(actual.ring().statistical_zero_test);
        for (actual, expected) in actual.into_iter().zip(&expected) {
            assert_eq!(actual.exponents, expected.exponents);
            assert!(
                (actual.coefficient - expected.coefficient)
                    .together()
                    .is_zero()
            );
        }
    }
}

#[test]
fn opaque_pi_variable_does_not_admit_other_evaluators_or_floats() {
    let p = prepared();
    for spectator in [
        symbolica::transcendental::zeta().call(3),
        Atom::var(symbolica::transcendental::euler_gamma()),
        Atom::var(Symbol::E),
        Atom::num(0.25_f64),
    ] {
        assert!(collect_opaque(&p, &(&p.scalar_products[0] * spectator)).is_none());
    }
}

fn opaque_shape(p: &PreparedScalarProducts, expression: &Atom) -> Option<Shape> {
    let mut admission: Admission<'_> = Admission {
        prepared: p,
        heads: BTreeMap::new(),
        variables: Vec::new(),
        visited: 0,
        policy: CoefficientPolicy::RationalOpaque,
        opaque_heads: BTreeMap::new(),
    };
    admission
        .build(expression.as_view(), 0)
        .map(|(_, shape, _)| shape)
}

#[test]
fn opaque_shape_shares_only_identical_denominators() {
    let p = prepared();
    let d = Atom::var(symbol("shared_denominator_d"));
    let denominator = d.pow(3) + d.pow(2) - &d * 2;
    let term = opaque_shape(&p, &(Atom::one() / denominator)).unwrap();
    assert_eq!(term.denominator, 3);
    let mut shared = term.clone();
    let mut old_bound = Some(term.clone());
    for _ in 1..16 {
        shared = shared.add(term.clone(), true).unwrap();
        old_bound = old_bound.and_then(|sum| sum.add(term.clone(), false));
    }
    assert_eq!(shared.numerator, 16);
    assert_eq!(shared.denominator, 3);
    assert_eq!(shared.denominator_degree, 3);
    assert!(
        old_bound.is_none(),
        "the previous estimate must exceed its bound"
    );

    let left = opaque_shape(&p, &(Atom::one() / (&d + 1))).unwrap();
    let right = opaque_shape(&p, &(Atom::one() / (&d + 2))).unwrap();
    let different = left.add(right, true).unwrap();
    assert_eq!(different.denominator, 4);
    assert_eq!(different.denominator_factors.unwrap().len(), 2);

    // Even algebraically equal, structurally different bases do not acquire
    // a common key by factorization or an implicit zero test.
    let expanded = opaque_shape(&p, &(Atom::one() / (d.pow(2) - 1))).unwrap();
    let factored = opaque_shape(&p, &(Atom::one() / ((&d - 1) * (&d + 1)))).unwrap();
    let distinct = expanded.add(factored, true).unwrap();
    // Symbolica distributes the inverse of a product over its two factors.
    // Both stay distinct from the expanded quadratic denominator.
    assert_eq!(
        distinct.denominator_factors.unwrap(),
        BTreeMap::from([(d.pow(2) - 1, 1), (&d - 1, 1), (&d + 1, 1)])
    );
}

#[test]
fn opaque_shape_keeps_unknown_inverse_denominators_conservative() {
    let p = prepared();
    let d = Atom::var(symbol("rational_inverse_d"));
    let input = (d.clone() + Atom::one() / (&d + 1)).pow(-1);
    let shape = opaque_shape(&p, &input).unwrap();
    assert!(shape.denominator_factors.is_none());
    let denominator = shape.denominator;
    let sum = shape.clone().add(shape, true).unwrap();
    assert_eq!(sum.denominator, denominator * denominator);
    assert!(sum.denominator_factors.is_none());
}

#[test]
fn opaque_repeated_denominator_coefficients_match_generic_and_keep_bounds() {
    let p = prepared();
    let d = Atom::var(symbol("repeated_denominator_d"));
    let denominator = d.pow(3) + d.pow(2) - &d * 2;
    let tensor = builder("repeated_denominator_tensor")
        .with_tags(["spenso::tensor"])
        .build()
        .unwrap();
    let mut expression = Atom::Zero;
    for index in 1..=16 {
        expression += (&p.scalar_products[0] + index).pow(2) * call(tensor, &[Atom::num(index)])
            / &denominator;
    }
    assert!(collect(&p, &expression).is_none());
    let actual = collect_opaque(&p, &expression).unwrap();
    let reference = expression.to_polynomial_in_vars::<u32>(p.scalar_product_variables.clone());
    assert_eq!(actual.variables(), &p.scalar_product_variables);
    assert_eq!(actual.nterms(), reference.nterms());
    for (actual, expected) in actual.into_iter().zip(&reference) {
        assert_eq!(actual.exponents, expected.exponents);
        assert!(
            (actual.coefficient - expected.coefficient)
                .together()
                .is_zero()
        );
    }
    // Sharing a denominator does not waive the power or polynomial-degree cap.
    assert!(collect_opaque(&p, &expression.pow(65)).is_none());
}

fn observed_rejection(run: impl FnOnce()) -> Option<super::super::rejection::OpaqueRejection> {
    let (rejection, _, _, _, _) = super::super::testing::observed(false, || {
        run();
        super::super::rejection::first()
    });
    rejection
}

#[test]
fn opaque_rejection_reports_shape_bound_and_denominator_relation() {
    use super::super::rejection::{DenominatorRelation, RejectionReason, RejectionStage};
    let p = prepared();
    let d = Atom::var(symbol("rejection_dimension"));
    let tensor = builder("rejection_tensor")
        .with_tags(["spenso::tensor"])
        .build()
        .unwrap();
    let polynomial = (&p.scalar_products[0] + &p.scalar_products[1]).pow(12);
    let expression = Atom::add_many(
        (1..=9).map(|index| &polynomial * call(tensor, &[Atom::num(index)]) / (&d + 1)),
    );
    let rejection = observed_rejection(|| {
        // Its stricter metadata refusal must not replace the opaque reason.
        assert!(collect(&p, &expression).is_none());
        assert!(collect_opaque(&p, &expression).is_none());
    })
    .unwrap();
    assert_eq!(rejection.reason, RejectionReason::NumeratorSupport);
    assert_eq!(rejection.stage, RejectionStage::ShapeAdd);
    assert_eq!(rejection.observed, Some(9 * 4096));
    assert_eq!(rejection.limit, Some(MAX_OPAQUE_SHAPE_SUPPORT));
    let shape = rejection.shape.unwrap();
    assert_eq!((shape.numerator, shape.denominator), (9 * 4096, 1));
    let denominators = rejection.denominators.unwrap();
    assert_eq!(denominators.relation, DenominatorRelation::Equal);
    assert_eq!(
        (
            denominators.left_factors,
            denominators.right_factors,
            denominators.shared_factors
        ),
        (0, 0, 0)
    );
    assert!(
        observed_rejection(|| {
            assert!(collect_opaque(&p, &p.scalar_products[0]).is_some());
        })
        .is_none()
    );
}

#[test]
fn opaque_rejection_distinguishes_admission_conversion_map_and_pair_work() {
    use super::super::rejection::{self, RejectionReason, RejectionStage};
    let p = prepared();
    let power = p.scalar_products[0].pow(65);
    let rejection = observed_rejection(|| assert!(collect_opaque(&p, &power).is_none())).unwrap();
    assert_eq!(rejection.reason, RejectionReason::PowerLimit);
    assert_eq!(rejection.stage, RejectionStage::ShapePower);
    assert_eq!((rejection.observed, rejection.limit), (Some(65), Some(64)));

    let callback = builder("rejection_callback")
        .with_normalization_function(|_, _| {})
        .build()
        .unwrap();
    let expression = &p.scalar_products[0] * call(callback, &[Atom::num(1)]);
    let rejection =
        observed_rejection(|| assert!(collect_opaque(&p, &expression).is_none())).unwrap();
    assert_eq!(rejection.reason, RejectionReason::SymbolPolicy);
    assert_eq!(rejection.stage, RejectionStage::Admission);

    let field = CoefficientField::new(GAUSSIAN.clone());
    let mut collector = Collector {
        prototype: Polynomial::new(&field, None, p.scalar_product_variables.clone()),
        coefficient_variables: Arc::new(Vec::new()),
        scalar_cache: HashMap::new(),
        pair_work: 0,
    };
    let spectator = Atom::var(symbol("rejection_auto_added_variable"));
    let rejection = observed_rejection(|| {
        let _attempt = rejection::Attempt::new();
        assert!(collector.scalar(&spectator).is_none());
    })
    .unwrap();
    assert_eq!(rejection.reason, RejectionReason::CoefficientVariableMap);
    assert_eq!(rejection.stage, RejectionStage::ScalarConversion);

    collector.pair_work = MAX_PAIR_WORK;
    let one = collector.prototype.one();
    let rejection = observed_rejection(|| {
        let _attempt = rejection::Attempt::new();
        assert!(collector.multiply(&one, &one).is_none());
    })
    .unwrap();
    assert_eq!(rejection.reason, RejectionReason::PairWork);
    assert_eq!(rejection.stage, RejectionStage::PolynomialMultiply);
    assert_eq!(
        (rejection.observed, rejection.limit),
        (Some(MAX_PAIR_WORK + 1), Some(MAX_PAIR_WORK))
    );
}

#[cfg(feature = "weighted-lowering-diagnostics")]
#[test]
fn opaque_rejection_public_scope_returns_snapshot_then_resets() {
    use crate::scalar_numerator::lowering_diagnostics;
    let p = prepared();
    let expression = p.scalar_products[0].pow(65);
    let (value, _, _, rejection) =
        lowering_diagnostics::scoped_with_opaque_rejection(false, || {
            assert!(collect_opaque(&p, &expression).is_none());
            assert!(lowering_diagnostics::first_opaque_rejection().is_some());
            17
        });
    assert_eq!(value, 17);
    assert_eq!(
        rejection.unwrap().reason,
        lowering_diagnostics::RejectionReason::PowerLimit
    );
    assert!(lowering_diagnostics::first_opaque_rejection().is_none());
    let (_, _, _, rejection) = lowering_diagnostics::scoped_with_opaque_rejection(false, || {
        assert!(collect_opaque(&p, &p.scalar_products[0]).is_some());
    });
    assert!(rejection.is_none());
}

#[test]
fn opaque_rejection_denominator_relations_use_structural_exponents() {
    use super::super::rejection::DenominatorRelation;
    let p = prepared();
    let d = Atom::var(symbol("rejection_factor_dimension"));
    let left = opaque_shape(&p, &(Atom::one() / (&d + 1))).unwrap();
    let right = opaque_shape(&p, &(Atom::one() / (&d + 1).pow(2))).unwrap();
    assert_eq!(
        left.denominator_counts(&right).relation,
        DenominatorRelation::LeftDividesRight
    );
    assert_eq!(
        right.denominator_counts(&left).relation,
        DenominatorRelation::RightDividesLeft
    );
    let overlapping = opaque_shape(&p, &(Atom::one() / ((&d + 1) * (&d + 2)))).unwrap();
    let relation = right.denominator_counts(&overlapping);
    assert_eq!(relation.relation, DenominatorRelation::Overlap);
    assert_eq!(
        (
            relation.left_factors,
            relation.right_factors,
            relation.shared_factors
        ),
        (1, 2, 1)
    );
    let disjoint = opaque_shape(&p, &(Atom::one() / (&d + 3))).unwrap();
    assert_eq!(
        left.denominator_counts(&disjoint).relation,
        DenominatorRelation::Disjoint
    );
    let unknown = opaque_shape(&p, &(d.clone() + Atom::one() / (&d + 1)).pow(-1)).unwrap();
    assert_eq!(
        left.denominator_counts(&unknown).relation,
        DenominatorRelation::Unknown
    );
}

fn inverse_admission(p: &PreparedScalarProducts) -> Admission<'_, MAX_OPAQUE_SHAPE_SUPPORT> {
    Admission {
        prepared: p,
        heads: BTreeMap::new(),
        variables: Vec::new(),
        visited: 0,
        policy: CoefficientPolicy::PolynomialOpaque,
        opaque_heads: BTreeMap::new(),
    }
}

fn compare_opaque_polynomial(p: &PreparedScalarProducts, expression: &Atom) {
    let hybrid = collect_opaque(p, expression).expect("hybrid opaque lane must admit fixture");
    let polynomial = collect_with_policy::<MAX_OPAQUE_SHAPE_SUPPORT>(
        p,
        expression,
        CoefficientPolicy::PolynomialOpaque,
    )
    .expect("polynomial policy must independently admit fixture");
    let reference = expression.to_polynomial_in_vars::<u32>(p.scalar_product_variables.clone());
    for actual in [hybrid, polynomial] {
        assert_eq!(actual.variables(), &p.scalar_product_variables);
        assert_eq!(actual.nterms(), reference.nterms());
        assert!(actual.ring().statistical_zero_test);
        for (actual, expected) in actual.into_iter().zip(&reference) {
            assert_eq!(actual.exponents, expected.exponents);
            assert!(
                (actual.coefficient - expected.coefficient)
                    .together()
                    .is_zero()
            );
        }
    }
}

#[test]
fn opaque_polynomial_maps_whole_inverse_powers_and_restores_complex_coefficients() {
    let p = prepared();
    let d = Atom::var(symbol("polynomial_inverse_d"));
    let first = (&d + 1).pow(-1);
    let second = (&d + 1).pow(-2);
    let third = (&d - 2).pow(-3);
    let tensor = builder("polynomial_inverse_tensor")
        .with_attributes(&[SymbolAttribute::Symmetric])
        .with_tags(["spenso::tensor"])
        .build()
        .unwrap();
    let spectator = call(tensor, &[&d + 1, Atom::num(7)]);
    let expression = &p.scalar_products[0]
        * ((Atom::one() + Atom::i()) * &first + &spectator * &second)
        + &p.scalar_products[1] * (&first + &third) * (Atom::num(2) - Atom::i())
        + (&p.scalar_products[0] + &p.scalar_products[1]).pow(2) * &spectator * &second;
    assert!(collect(&p, &expression).is_none());
    compare_opaque_polynomial(&p, &expression);

    let mut admission = inverse_admission(&p);
    let (plan, shape, has_coordinates) = admission.build(second.as_view(), 0).unwrap();
    assert!(!has_coordinates && matches!(plan, Plan::Scalar(_)));
    assert_eq!(
        (shape.numerator, shape.denominator, shape.numerator_degree),
        (1, 1, 1)
    );
    assert_eq!(admission.variables, vec![PolyVariable::Power(second)]);
    // Arguments of the inverse are scanned, not promoted to independent axes.
    assert!(
        !admission
            .variables
            .contains(&PolyVariable::Symbol(d.get_symbol().unwrap()))
    );
}

#[test]
fn opaque_polynomial_inverse_identities_are_zero_filtered_after_restoration() {
    let p = prepared();
    let d = Atom::var(symbol("polynomial_identity_d"));
    let pole = &d - 1;
    let inverse = pole.pow(-1);
    let identity = (d.pow(2) - 1) * &inverse - (&d + 1);
    assert!(
        !identity.is_zero(),
        "fixture must retain its rational identity"
    );
    let variables = Arc::new(vec![
        PolyVariable::Symbol(d.get_symbol().unwrap()),
        PolyVariable::Power(inverse),
    ]);
    let formal = OpaqueCoefficientRing::convert(&identity, &variables).unwrap();
    assert!(
        !formal.is_zero(),
        "formal inverse arithmetic must not assume its inverse relation"
    );
    assert!(
        OpaqueCoefficientRing::expression(&formal)
            .together()
            .is_zero()
    );
    let expression = &p.scalar_products[0] * &identity;
    compare_opaque_polynomial(&p, &expression);
    assert!(collect_opaque(&p, &expression).unwrap().is_zero());

    // Different normalized inverse atoms can encode the same rational function.
    // Only reconstruction and the unchanged AtomField policy remove this zero.
    let inverse_identity = (d.pow(2) - 1).pow(-1) - (&d - 1).pow(-1) * (&d + 1).pow(-1);
    assert!(!inverse_identity.is_zero());
    let mixed = &p.scalar_products[0] * inverse_identity + &p.scalar_products[1] * (&d + 3).pow(-2);
    compare_opaque_polynomial(&p, &mixed);
    assert_eq!(collect_opaque(&p, &mixed).unwrap().nterms(), 1);
}

#[test]
fn opaque_polynomial_inverse_scanner_keeps_coordinate_and_behavior_guards() {
    let p = prepared();
    let d = Atom::var(symbol("polynomial_guard_d"));
    let passive = builder("polynomial_guard_tensor")
        .with_tags(["spenso::tensor"])
        .build()
        .unwrap();
    let callback = builder("polynomial_guard_callback")
        .with_normalization_function(|_, _| {})
        .build()
        .unwrap();
    let evaluator = builder("polynomial_guard_evaluator")
        .with_evaluation_info(EvaluationInfo::new())
        .build()
        .unwrap();
    let series = builder("polynomial_guard_series")
        .with_series_function(|_| None)
        .build()
        .unwrap();
    let forbidden = [
        &d + &p.scalar_products[0],
        &d + call(passive, &[&p.scalar_products[1] + 1]),
        &d + &p.loop_momenta[0],
        &d + Atom::num(0.125_f64),
        &d + call(callback, &[Atom::num(1)]),
        &d + call(evaluator, &[Atom::num(1)]),
        &d + call(series, &[Atom::num(1)]),
        &d + symbolica::transcendental::zeta().call(3),
        &d + (&d + 1).pow(65),
        &d + (&d + 1).pow(symbolica::parse!("1/2")),
    ];
    for base in forbidden {
        let expression = &p.scalar_products[0] * base.pow(-1);
        assert!(
            collect_with_policy::<MAX_OPAQUE_SHAPE_SUPPORT>(
                &p,
                &expression,
                CoefficientPolicy::PolynomialOpaque
            )
            .is_none(),
            "accepted forbidden inverse: {expression}"
        );
    }
    assert!(
        collect_with_policy::<MAX_OPAQUE_SHAPE_SUPPORT>(
            &p,
            &((&d + 1).pow(-65)),
            CoefficientPolicy::PolynomialOpaque
        )
        .is_none()
    );
    // The rational-first baseline delegates naked loop-label rejection to the
    // service's scalar-syntax boundary. Retain that public guard independently
    // of this direct polynomial-policy scanner regression.
    let artifact = crate::foundry::artifact::derive_one_loop_unit_mass_tadpole().unwrap();
    let service_dot = builder("polynomial_inverse_service_dot")
        .with_attributes(&[SymbolAttribute::Symmetric, SymbolAttribute::Linear])
        .build()
        .unwrap();
    let service = crate::scalar_numerator::FamilyScalarNumeratorService::try_new(
        artifact.family(),
        service_dot,
        p.loop_momenta.clone(),
        Default::default(),
    )
    .unwrap();
    let error = service
        .lower_weighted(
            &(&d + &p.loop_momenta[0]).pow(-1),
            &crate::family::IntegralKey::try_new([1]).unwrap(),
            &Atom::one(),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        crate::scalar_numerator::ScalarNumeratorError::LoopMomentumOutsideScalarProduct { .. }
    ));
    // Labels with harmless arithmetic and tensor metadata remain permitted.
    compare_opaque_polynomial(
        &p,
        &(&p.scalar_products[0] / (&d + call(passive, &[&d + 1]))),
    );
}

#[test]
fn opaque_polynomial_inverse_conversion_preserves_variable_maps_and_resource_limits() {
    let p = prepared();
    let d = Atom::var(symbol("polynomial_map_d"));
    let inverse = (&d + 1).pow(-1);
    assert!(OpaqueCoefficientRing::convert(&inverse, &Arc::new(Vec::new())).is_none());
    let variables = Arc::new(vec![PolyVariable::Power(inverse.clone())]);
    let value = OpaqueCoefficientRing::convert(&inverse, &variables).unwrap();
    assert_eq!(value.variables(), &variables);
    assert_eq!(value.nterms(), 1);

    let ring = OpaqueCoefficientRing::new(GAUSSIAN.clone());
    let mut collector = Collector {
        prototype: Polynomial::new(&ring, None, p.scalar_product_variables.clone()),
        coefficient_variables: variables,
        scalar_cache: HashMap::new(),
        pair_work: MAX_PAIR_WORK,
    };
    let one = collector.prototype.one();
    assert!(collector.multiply(&one, &one).is_none());
    assert!(collect_opaque(&p, &p.scalar_products[0].pow(65)).is_none());
    assert!(
        collect_opaque(
            &p,
            &((&p.scalar_products[0] + &p.scalar_products[1]).pow(16) * inverse)
        )
        .is_none()
    );

    // Wrapping a large scalar polynomial in one inverse avoids expansion, but
    // does not bypass node/depth, exponent, numeric or hidden-coordinate scans.
    let nested = (&d + 2).pow(64) + (&d + 3).pow(64);
    let expression = &p.scalar_products[0] * nested.pow(-1);
    let mut admission = inverse_admission(&p);
    assert!(admission.build(expression.as_view(), 0).is_some());
    let mut exhausted = inverse_admission(&p);
    exhausted.visited = MAX_NODES;
    assert!(exhausted.build(expression.as_view(), 0).is_none());
    assert!(
        inverse_admission(&p)
            .build(expression.as_view(), MAX_DEPTH + 1)
            .is_none()
    );
}

#[test]
fn opaque_hybrid_preserves_rational_first_choice() {
    let p = prepared();
    let d = Atom::var(symbol("hybrid_legacy_d"));
    let tensor = builder("hybrid_legacy_tensor")
        .with_tags(["spenso::tensor"])
        .build()
        .unwrap();
    let expression =
        &p.scalar_products[0] * call(tensor, &[Atom::num(1)]) * (d.pow(2) - 1) / (&d - 1);
    let rational =
        collect_with_policy::<MAX_SUPPORT>(&p, &expression, CoefficientPolicy::RationalOpaque)
            .unwrap();
    let polynomial = collect_with_policy::<MAX_OPAQUE_SHAPE_SUPPORT>(
        &p,
        &expression,
        CoefficientPolicy::PolynomialOpaque,
    )
    .unwrap();
    let rational_atom = rational.into_iter().next().unwrap().coefficient;
    let polynomial_atom = polynomial.into_iter().next().unwrap().coefficient;
    assert_ne!(
        rational_atom, polynomial_atom,
        "fixture must distinguish canonical rational cancellation from formal inverse restoration"
    );
    let refusal = observed_rejection(|| {
        let hybrid = collect_opaque(&p, &expression).unwrap();
        let hybrid_atom = hybrid.into_iter().next().unwrap().coefficient;
        assert_eq!(
            hybrid_atom, rational_atom,
            "legacy success must return before polynomial conversion"
        );
    });
    assert!(refusal.is_none());
    compare_opaque_polynomial(&p, &expression);
}

#[test]
fn opaque_hybrid_polynomial_shape_budget_admits_small_output() {
    let p = prepared();
    let base = &p.scalar_products[0] + &p.scalar_products[1];
    // The unchanged strict/rational estimate is2^13=8192 at its boundary.
    assert!(collect(&p, &base.pow(13)).is_some());
    for power in [14, 15] {
        let expression = base.pow(power);
        assert!(collect(&p, &expression).is_none());
        assert!(
            collect_with_policy::<MAX_SUPPORT>(&p, &expression, CoefficientPolicy::RationalOpaque,)
                .is_none()
        );
        let (_, shape, _) = inverse_admission(&p)
            .build(expression.as_view(), 0)
            .unwrap();
        assert_eq!(shape.numerator, 1usize << power);
        assert!(shape.numerator > MAX_SUPPORT && shape.numerator <= MAX_OPAQUE_SHAPE_SUPPORT);
        let refusal = observed_rejection(|| {
            let result = collect_opaque(&p, &expression).unwrap();
            assert_eq!(result.nterms(), power as usize + 1);
        });
        assert!(
            refusal.is_none(),
            "the failed legacy estimate must not contaminate fallback success"
        );
        compare_opaque_polynomial(&p, &expression);
    }
    // This identity needs restoration of inverse atoms before zero filtering.
    // Its rational estimate exceeds8192, so the hybrid must reach the new
    // polynomial path rather than satisfying this check through the legacy one.
    let d = Atom::var(symbol("hybrid_fallback_zero_d"));
    let identity = (d.pow(2) - 1) / (&d - 1) - (&d + 1);
    assert!(!identity.is_zero());
    let zero = base.pow(13) * identity;
    assert!(
        collect_with_policy::<MAX_SUPPORT>(&p, &zero, CoefficientPolicy::RationalOpaque,).is_none()
    );
    let (_, shape, _) = inverse_admission(&p).build(zero.as_view(), 0).unwrap();
    assert_eq!(shape.numerator, MAX_OPAQUE_SHAPE_SUPPORT);
    let refusal = observed_rejection(|| {
        assert!(collect_opaque(&p, &zero).unwrap().is_zero());
    });
    assert!(refusal.is_none());
    compare_opaque_polynomial(&p, &zero);
}

#[test]
fn opaque_hybrid_shape_budget_rejects_above_boundary() {
    use super::super::rejection::{RejectionReason, RejectionStage};
    let p = prepared();
    let base = &p.scalar_products[0] + &p.scalar_products[1];
    let d = Atom::var(symbol("hybrid_boundary_d"));
    // Whole Add bound32768+1 crosses the opaque budget by exactly one.
    let expression = base.pow(15) + &d * &p.scalar_products[0];
    let refusal =
        observed_rejection(|| assert!(collect_opaque(&p, &expression).is_none())).unwrap();
    assert_eq!(refusal.reason, RejectionReason::NumeratorSupport);
    assert_eq!(refusal.stage, RejectionStage::ShapeAdd);
    assert_eq!(refusal.observed, Some(MAX_OPAQUE_SHAPE_SUPPORT + 1));
    assert_eq!(refusal.limit, Some(MAX_OPAQUE_SHAPE_SUPPORT));
    assert!(collect_opaque(&p, &base.pow(16)).is_none());
    assert!(collect_opaque(&p, &p.scalar_products[0].pow(65)).is_none());
}

#[test]
fn opaque_hybrid_accumulated_coefficient_support_stays_bounded() {
    use super::super::rejection::{RejectionReason, RejectionStage};
    let p = prepared();
    let a = Atom::var(symbol("hybrid_support_a"));
    let b = Atom::var(symbol("hybrid_support_b"));
    let c = Atom::var(symbol("hybrid_support_c"));
    let d = Atom::var(symbol("hybrid_support_d"));
    let dense = |variable: &Atom, terms: i32| Atom::add_many((0..terms).map(|i| variable.pow(i)));
    // Each scalar input has31 terms. Outer support stays at most4, while
    // the final constant coefficient has31^3=29791 formal terms. No individual
    // scalar conversion sees that oversized coefficient; multiplication does.
    let multiplication = (&p.scalar_products[0] + dense(&a, 31))
        * (&p.scalar_products[0] + dense(&b, 31))
        * (&p.scalar_products[0] + dense(&c, 31));
    // Each summand has a4096-term scalar coefficient; the third accumulation
    // reaches12288 terms, still with only one outer coordinate monomial.
    let scalar = dense(&a, 16) * dense(&b, 16) * dense(&c, 16);
    let addition = &p.scalar_products[0] * &scalar
        + &p.scalar_products[0] * &scalar * &d
        + &p.scalar_products[0] * &scalar * d.pow(2);
    for (expression, expected_stage, expected_support) in [
        (
            multiplication,
            RejectionStage::PolynomialMultiply,
            31usize.pow(3),
        ),
        (addition, RejectionStage::PolynomialAdd, 3 * 16usize.pow(3)),
    ] {
        let (_, shape, _) = inverse_admission(&p)
            .build(expression.as_view(), 0)
            .unwrap();
        assert!(shape.numerator <= MAX_OPAQUE_SHAPE_SUPPORT);
        assert!(
            collect_with_policy::<MAX_SUPPORT>(&p, &expression, CoefficientPolicy::RationalOpaque,)
                .is_none()
        );
        let refusal =
            observed_rejection(|| assert!(collect_opaque(&p, &expression).is_none())).unwrap();
        // The earlier legacy Shape rejection must not hide the final polynomial
        // coefficient refusal, and the actual support limit remains8192.
        assert_eq!(refusal.reason, RejectionReason::CoefficientSupport);
        assert_eq!(refusal.stage, expected_stage);
        assert_eq!(refusal.observed, Some(expected_support));
        assert_eq!(refusal.limit, Some(MAX_SUPPORT));
    }
}
