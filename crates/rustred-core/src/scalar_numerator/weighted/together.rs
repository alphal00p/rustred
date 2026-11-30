//! `together()` of one lowering weight: the same Atom as Symbolica's, without
//! its quadratic cost on large sums.
//!
//! Symbolica writes a sum over a common denominator by converting it to a
//! factorized rational polynomial one term at a time. Every function call met
//! for the first time (a spectator such as a Dirac matrix or a metric) extends
//! the variable map and is unified with the accumulated value, which is
//! quadratic in the number of variables; and every term is added to the
//! accumulated numerator, which is copied and divided by each denominator
//! factor at each addition, which is quadratic in the number of terms. Weights
//! of tensor-reduced fermion numerators have thousands of such terms and
//! hundreds of such calls.
//!
//! Here the complete variable map is built first, in the converter's own order
//! (first occurrence in a depth-first walk of the received weight, a function
//! call being one opaque variable; over Q(i) also the imaginary unit, which
//! the converter adds where it first inverts a denominator that splits over
//! the Gaussian rationals, such as d^2+1), the expanded terms are collected per
//! denominator, and the grouped expression is converted with that map: each
//! collected numerator is a polynomial and converts in one bulk step. Given its
//! variable order and coefficient field, a factorized rational polynomial is
//! canonical (fully reduced; primitive numerator with a positive leading
//! coefficient; irreducible denominator factors with positive leading
//! coefficients), so the conversion of an equal expression is the same, and it
//! is written back exactly as `together` writes it.
//!
//! Small weights, weights with few polynomial variables (there Symbolica's
//! conversion is not slower than the expansion and grouping), anything
//! outside the admitted grammar (exponents that are not integers, numbers that
//! are not exact rationals or complex rationals, built-in symbols and
//! functions) and any conversion error keep Symbolica's own `together`.
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use symbolica::atom::{Atom, AtomCore, AtomView};
use symbolica::domains::algebraic::{AlgebraicExtension, AlgebraicNumber};
use symbolica::domains::float::{Complex, FloatField};
use symbolica::domains::rational::RationalField;
use symbolica::prelude::{CoefficientView, PolyVariable, Q, Rational, Z};

/// Below this size (bytes of the received weight) `together` is cheap and is
/// kept as it is.
const MIN_BYTES: usize = 4096;

/// Below this many polynomial variables `together` is kept as well. Its cost
/// grows with the variables (each new one is unified with the accumulated
/// value), while the grouped conversion pays for the expansion of the weight.
/// Measured on the weights of a two-loop electroweak boson call (15 to 23
/// variables: together 14.0 s, grouped 19.4 s over 1,474 weights) and of a
/// fermion call (64 to 127 variables: 0.30 s vs 0.47 s; 256 and more:
/// 555 s vs 101 s).
const MIN_VARIABLES: usize = 128;

pub(super) fn together(weight: &Atom) -> Atom {
    if weight.as_view().get_byte_size() < MIN_BYTES {
        return weight.together();
    }
    grouped(weight, MIN_VARIABLES).unwrap_or_else(|| weight.together())
}

/// `None` (keep `together`) below `min_variables` polynomial variables or
/// outside the admitted grammar.
fn grouped(weight: &Atom, min_variables: usize) -> Option<Atom> {
    // The field is chosen on the received weight, as `together` chooses it.
    let complex = weight.as_view().has_complex_coefficients();
    let mut walk = VariableWalk {
        seen: HashSet::new(),
        variables: Vec::new(),
        imaginary: complex.then(|| AlgebraicExtension::complex(Q).poly().get_vars_ref()[0].clone()),
        inverted: HashSet::new(),
    };
    walk.visit(weight.as_view())?;
    if walk.variables.len() < min_variables {
        return None;
    }
    let variables = Arc::new(walk.variables);
    let expanded = weight.expand();
    let terms = match expanded.as_view() {
        AtomView::Add(sum) => sum.iter().collect::<Vec<_>>(),
        _ => return None,
    };
    let mut groups = BTreeMap::<Atom, Vec<Atom>>::new();
    for term in terms {
        let factors = match term {
            AtomView::Mul(product) => product.iter().collect::<Vec<_>>(),
            factor => vec![factor],
        };
        let (denominator, numerator): (Vec<_>, Vec<_>) =
            factors.into_iter().partition(|factor| match factor {
                AtomView::Pow(power) => Rational::try_from(power.get_base_exp().1)
                    .is_ok_and(|exponent| exponent.is_negative()),
                _ => false,
            });
        groups
            .entry(Atom::mul_many(denominator))
            .or_default()
            .push(Atom::mul_many(numerator));
    }
    let expression = Atom::add_many(
        groups
            .into_iter()
            .map(|(denominator, numerators)| denominator * Atom::add_many(numerators)),
    );
    if complex {
        let field = AlgebraicExtension::complex(Q);
        let polynomial = expression
            .try_to_factorized_rational_polynomial::<_, _, u32>(&field, &field, &variables)
            .ok()?;
        (polynomial.get_variables() == variables.as_slice()).then_some(())?;
        let exact = |coefficient: &AlgebraicNumber<RationalField>| {
            Complex::new(
                coefficient.poly().get_constant(),
                coefficient
                    .poly()
                    .coefficient(&[1])
                    .unwrap_or(Rational::from(0)),
            )
        };
        let native = FloatField::from_rep(Complex::new(Rational::from(0), Rational::from(1)));
        let numerator = Atom::num(exact(&polynomial.numer_coeff))
            * polynomial
                .numerator
                .map_coeff(exact, native.clone())
                .to_expression();
        let mut denominator = Atom::num(exact(&polynomial.denom_coeff));
        for (factor, exponent) in polynomial.denominators {
            denominator *= factor
                .map_coeff(exact, native.clone())
                .to_expression()
                .pow(exponent);
        }
        Some(numerator / denominator)
    } else {
        let polynomial = expression
            .try_to_factorized_rational_polynomial::<_, _, u32>(&Q, &Z, &variables)
            .ok()?;
        (polynomial.get_variables() == variables.as_slice()).then_some(())?;
        let numerator = Atom::num(polynomial.numer_coeff) * polynomial.numerator.to_expression();
        let mut denominator = Atom::num(polynomial.denom_coeff);
        for (factor, exponent) in polynomial.denominators {
            denominator *= factor.to_expression().pow(exponent);
        }
        Some(numerator / denominator)
    }
}

/// The variables of the factorized converter, in its order: first occurrence
/// in a depth-first, left-to-right walk; a symbol or a function call is one
/// variable, an integer power contributes its base. Over Q(i) the converter
/// factors the base of every negative power when it inverts it; the first
/// base whose factors involve the imaginary unit (a base that splits over the
/// Gaussian rationals) adds the unit as a variable right after the variables
/// met so far. `None` outside the admitted grammar.
struct VariableWalk<'a> {
    seen: HashSet<AtomView<'a>>,
    variables: Vec<PolyVariable>,
    /// The imaginary unit's variable, for a weight with complex coefficients.
    imaginary: Option<PolyVariable>,
    /// Negative-power bases already inverted (over Q(i) only).
    inverted: HashSet<AtomView<'a>>,
}

impl<'a> VariableWalk<'a> {
    fn visit(&mut self, view: AtomView<'a>) -> Option<()> {
        match view {
            AtomView::Num(number) => matches!(
                number.get_coeff_view(),
                CoefficientView::Natural(..) | CoefficientView::Large(..)
            )
            .then_some(()),
            AtomView::Var(variable) => {
                let symbol = variable.get_symbol();
                if symbol.is_builtin() {
                    return None;
                }
                if self.seen.insert(view) {
                    self.variables.push(PolyVariable::Symbol(symbol));
                }
                Some(())
            }
            AtomView::Fun(function) => {
                let symbol = function.get_symbol();
                if symbol.is_builtin() {
                    return None;
                }
                if self.seen.insert(view) {
                    self.variables
                        .push(PolyVariable::Function(symbol, view.to_owned()));
                }
                Some(())
            }
            AtomView::Pow(power) => {
                let (base, exponent) = power.get_base_exp();
                let exponent = Rational::try_from(exponent).ok()?;
                if !exponent.is_integer() || exponent.is_zero() {
                    return None;
                }
                exponent.numerator().to_i64()?;
                self.visit(base)?;
                if exponent.is_negative() {
                    self.invert(base)?;
                }
                Some(())
            }
            AtomView::Mul(product) => {
                for factor in product.iter() {
                    self.visit(factor)?;
                }
                Some(())
            }
            AtomView::Add(sum) => {
                for term in sum.iter() {
                    self.visit(term)?;
                }
                Some(())
            }
        }
    }

    /// Over Q(i): whether inverting `base` makes the converter add the
    /// imaginary unit, decided by the converter itself on `1/base` alone.
    fn invert(&mut self, base: AtomView<'a>) -> Option<()> {
        let Some(imaginary) = &self.imaginary else {
            return Some(());
        };
        if self.variables.contains(imaginary) || !self.inverted.insert(base) {
            return Some(());
        }
        let field = AlgebraicExtension::complex(Q);
        let inverse = base
            .to_owned()
            .pow(Atom::num(-1))
            .try_to_factorized_rational_polynomial::<_, _, u32>(&field, &field, None)
            .ok()?;
        if inverse.get_variables().contains(imaginary) {
            self.variables.push(imaginary.clone());
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symbolica::parse;

    /// Identical Atoms to Symbolica's `together` on large sums with opaque
    /// spectators, regulator denominators, complex and rational coefficients,
    /// collected factors and powers of sums.
    #[test]
    fn grouped_together_is_symbolica_together() {
        let spectators = [
            "f(1,x)",
            "f(2,x)",
            "g(1,2)",
            "g(2,3)",
            "h(1)*f(1,x)",
            "f(3,y)^2",
            "g(1,2)*g(2,3)",
        ];
        let denominators = [
            "1",
            "(d-2)^-1",
            "(d-2)^-1*(d+2)^-1",
            "d^-1*(d-4)^-2",
            "(2*d-3)^-1*(d-2)^-1",
            "m^-2",
        ];
        let numerators = ["1", "d", "3*d^2-7", "-5/3", "(d-1)*(d+1)", "2*𝑖*d", "1+𝑖"];
        for (complex, rounds) in [(false, 3usize), (true, 3usize)] {
            for round in 0..rounds {
                let mut terms = Vec::new();
                for copy in 0..4 {
                    for (s, spectator) in spectators.iter().enumerate() {
                        let spectator = spectator.replace('x', &format!("x{copy}"));
                        for (r, denominator) in denominators.iter().enumerate() {
                            let index = (s * 7 + r * 3 + round + copy) % numerators.len();
                            let numerator = numerators[index];
                            if !complex && numerator.contains('𝑖') {
                                continue;
                            }
                            terms.push(format!("({numerator})*({denominator})*{spectator}"));
                        }
                    }
                }
                // a collected common factor and a power of a sum, as in
                // collect_factors output
                let text = format!(
                    "(d-2)^-1*(f(1,x)+g(1,2))^2*(d+{round}) + ({})",
                    terms.join("+")
                );
                let weight = parse!(&text);
                assert!(weight.as_view().get_byte_size() >= MIN_BYTES, "{round}");
                let expected = weight.together();
                let actual = grouped(&weight, 0).expect("admitted");
                assert_eq!(actual, expected, "complex {complex} round {round}");
                assert_eq!(together(&weight), expected);
            }
        }
    }

    /// A denominator that splits over Q(i) (d^2+1 = (d-i)(d+i)) makes the
    /// converter add the imaginary unit as a variable; the walk adds it at the
    /// same place.
    #[test]
    fn gaussian_splitting_denominator_is_symbolica_together() {
        let terms = (0..40)
            .map(|k| {
                format!(
                    "a*b*f({k})*(d^2+1)^-1*(-3𝑖/4) + 2*a*f({})*(d^2+1)^-1 + g({k})*(d-2)^-1",
                    k + 100
                )
            })
            .collect::<Vec<_>>()
            .join("+");
        let weight = parse!(&format!("h(1)*(d+3)^-1 + {terms}"));
        assert!(weight.as_view().get_byte_size() >= MIN_BYTES);
        let field = AlgebraicExtension::complex(Q);
        let imaginary = field.poly().get_vars_ref()[0].clone();
        let symbolica = weight
            .try_to_factorized_rational_polynomial::<_, _, u32>(&field, &field, None)
            .unwrap();
        assert!(symbolica.get_variables().contains(&imaginary));
        assert_eq!(grouped(&weight, 0).expect("admitted"), weight.together());
    }

    #[test]
    fn cancellation_to_zero_and_to_a_polynomial() {
        // f(k)*(d-2)/(d-2) - f(k) vanishes only over the common denominator
        let zero = (0..60)
            .map(|k| format!("f({k})*d*(d-2)^-1 - 2*f({k})*(d-2)^-1 - f({k})"))
            .collect::<Vec<_>>()
            .join("+");
        let zero = parse!(&zero);
        assert!(zero.as_view().get_byte_size() >= MIN_BYTES);
        assert_eq!(grouped(&zero, 0).unwrap(), zero.together());
        assert!(zero.together().is_zero());
        // (d^2-4)/(d-2) = d+2, plus a remainder over (d-2)^2
        let polynomial = (0..60)
            .map(|k| format!("f({k})*(d^2-4)*(d-2)^-1 + g({k})*(d-2)^-2"))
            .collect::<Vec<_>>()
            .join("+");
        let polynomial = parse!(&polynomial);
        assert_eq!(grouped(&polynomial, 0).unwrap(), polynomial.together());
    }

    #[test]
    fn outside_the_grammar_keeps_symbolica() {
        for text in [
            "f(x)^(1/2)*(d-2)^-1",
            "x^y*(d-2)^-1",
            "exp(x)*(d-2)^-1",
            "1.5*f(x)",
        ] {
            let weight = parse!(text);
            assert!(grouped(&weight, 0).is_none(), "{text}");
        }
    }
}
