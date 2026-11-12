use super::*;
use symbolica::{
    atom::{FunctionBuilder, NamespacedSymbol, SymbolAttribute, SymbolBuilder},
    parse,
};

fn symbol(name: &str) -> Symbol {
    SymbolBuilder::new(NamespacedSymbol::try_parse(format!("weighted_exact_test::{name}")).unwrap())
        .build()
        .unwrap()
}
fn prepared() -> PreparedScalarProducts {
    let x = symbol("x");
    let y = symbol("y");
    PreparedScalarProducts {
        dot_head: symbol("dot"),
        loop_momenta: Vec::new(),
        external_momenta: Vec::new(),
        scalar_products: vec![Atom::var(x), Atom::var(y)],
        scalar_product_variables: Arc::new(vec![PolyVariable::Symbol(x), PolyVariable::Symbol(y)]),
        limits: Default::default(),
    }
}
fn differential(expression: &Atom) -> MultivariatePolynomial<AtomField, u32> {
    let prepared = prepared();
    let exact =
        collect(&prepared, expression).expect("exact coefficient lane must admit this input");
    let ordinary =
        expression.to_polynomial_in_vars::<u32>(prepared.scalar_product_variables.clone());
    assert_eq!(exact.variables(), ordinary.variables());
    let weights = |poly: &MultivariatePolynomial<AtomField, u32>| {
        poly.into_iter()
            .filter_map(|term| {
                let value = term.coefficient.together();
                (!value.is_zero()).then(|| (term.exponents.to_vec(), value))
            })
            .collect::<BTreeMap<_, _>>()
    };
    let left = weights(&exact);
    let right = weights(&ordinary);
    assert_eq!(
        left.keys().collect::<Vec<_>>(),
        right.keys().collect::<Vec<_>>()
    );
    for (key, value) in left {
        assert!((value - &right[&key]).together().is_zero());
    }
    exact
}

#[test]
fn exact_coefficient_cancellation_removes_middle_monomial() {
    let p = prepared();
    let x = &p.scalar_products[0];
    let d = Atom::var(symbol("d"));
    let left = &d / (&d - 1);
    let right = (&d.pow(2) - &d) / (&d - 1).pow(2);
    let expression = (x + left) * (x - right);
    let result = differential(&expression);
    assert_eq!(result.nterms(), 2);
    assert!(result.into_iter().all(|term| term.exponents != [1, 0]));
}

#[test]
fn exact_gaussian_coefficient_arithmetic_uses_i_squared_minus_one() {
    let p = prepared();
    let x = &p.scalar_products[0];
    let expression = (x + Atom::i()) * (x - Atom::i());
    let result = differential(&expression);
    assert_eq!(result.nterms(), 2);
    let coefficients = result
        .into_iter()
        .map(|term| term.coefficient.clone())
        .collect::<Vec<_>>();
    assert!(
        coefficients
            .iter()
            .all(|coefficient| coefficient == &Atom::one())
    );
}

#[test]
fn exact_dimension_mass_and_complex_rational_coefficients_match_generic() {
    let p = prepared();
    let x = &p.scalar_products[0];
    let y = &p.scalar_products[1];
    let d = Atom::var(symbol("d"));
    let mass = Atom::var(symbol("mass"));
    let coefficient = (Atom::num(2) + Atom::i()) * (&d + 1) / ((&d - 3) * &mass);
    differential(&((x - &mass).pow(3) * (y + &mass).pow(2) * coefficient));
}

#[test]
fn exact_scalar_variable_attributes_admit_the_rstar_auxiliary_mass() {
    let p = prepared();
    let x = &p.scalar_products[0];
    let d = Atom::var(symbol("d"));
    for (name, attributes) in [
        ("rstar_mass_squared", vec![SymbolAttribute::Scalar]),
        (
            "positive_mass_squared",
            vec![
                SymbolAttribute::Scalar,
                SymbolAttribute::Real,
                SymbolAttribute::Positive,
            ],
        ),
        ("integer_parameter", vec![SymbolAttribute::Integer]),
    ] {
        let parameter = SymbolBuilder::new(
            NamespacedSymbol::try_parse(format!("weighted_exact_test::{name}")).unwrap(),
        )
        .with_attributes(attributes)
        .build()
        .unwrap();
        let mass = Atom::var(parameter);
        differential(&((x - &mass).pow(3) * Atom::i() * (&d + 1) / ((&d - 3) * &mass)));
    }
}

#[test]
fn exact_formal_function_calls_are_distinct_coefficient_variables() {
    let p = prepared();
    let x = &p.scalar_products[0];
    let f1 = parse!("weighted_exact_test::f(weighted_exact_test::a)");
    let f2 = parse!("weighted_exact_test::f(weighted_exact_test::b)");
    let expression = (x + &f1) * (x - &f2);
    let result = differential(&expression);
    assert_eq!(result.variables(), &p.scalar_product_variables);
    assert_eq!(result.nterms(), 3);
}

#[test]
fn exact_lane_declines_analytic_and_arithmetic_label_functions() {
    let p = prepared();
    for scalar in [
        parse!("sin(weighted_exact_test::d)"),
        parse!("weighted_exact_test::f(weighted_exact_test::a+1)"),
        parse!("sqrt(weighted_exact_test::d)"),
    ] {
        assert!(collect(&p, &(p.scalar_products[0].clone() * scalar)).is_none());
    }
}

#[test]
fn exact_lane_declines_nonpolynomial_coordinate_dependence() {
    let p = prepared();
    assert!(collect(&p, &p.scalar_products[0].pow(-1)).is_none());
    assert!(
        collect(
            &p,
            &parse!("weighted_exact_test::f(weighted_exact_test::x)")
        )
        .is_none()
    );
}

#[test]
fn exact_lane_respects_diagnostics_and_conservative_work_fallback() {
    let mut p = prepared();
    let expression = &p.scalar_products[0] + Atom::var(symbol("d"));
    p.limits.diagnostics_enabled = true;
    assert!(collect(&p, &expression).is_none());
    p.limits.diagnostics_enabled = false;
    assert!(collect(&p, &expression.pow(65)).is_none());
}

#[test]
fn exact_map_guard_refuses_corrupted_coordinate_mapping() {
    let mut p = prepared();
    // A coordinate disguised as a scalar in the field would corrupt axes;
    // the source coordinate map must also have the declared cardinality.
    p.scalar_product_variables = Arc::new(vec![PolyVariable::Symbol(symbol("z"))]);
    assert!(collect(&p, &p.scalar_products[0]).is_none());
}

#[test]
fn exact_lane_declines_attributed_and_callback_heads() {
    let p = prepared();
    let symmetric = SymbolBuilder::new(
        NamespacedSymbol::try_parse("weighted_exact_test::symmetric_head").unwrap(),
    )
    .with_attributes(vec![SymbolAttribute::Symmetric])
    .build()
    .unwrap();
    let callback = SymbolBuilder::new(
        NamespacedSymbol::try_parse("weighted_exact_test::callback_head").unwrap(),
    )
    .with_normalization_function(|_, _| {})
    .build()
    .unwrap();
    for head in [symmetric, callback] {
        let scalar = FunctionBuilder::new(head)
            .add_arg(Atom::var(symbol("a")))
            .finish();
        assert!(collect(&p, &(p.scalar_products[0].clone() * scalar)).is_none());
    }
}

#[test]
fn exact_lane_declines_floating_point_numeric_coefficients() {
    let p = prepared();
    let expression = p.scalar_products[0].clone() * Atom::num(0.125_f64);
    assert!(collect(&p, &expression).is_none());
}
