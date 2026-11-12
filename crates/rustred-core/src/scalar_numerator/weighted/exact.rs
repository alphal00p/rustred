//! Bounded exact coefficient arithmetic for weighted numerator lowering.
//!
//! The outer variables are ONLY the admitted denominator coordinates. Scalar
//! coefficients live in Q(i)(spectators), so cancellation tests inspect an
//! empty rational-polynomial numerator, never a statistical Atom zero test.
//! The opaque path first retains rational arithmetic for established cases.
//! On a bounded admission miss it tries Q(i)[spectators, whole scalar inverse
//! atoms], avoiding spectator polynomial GCDs. Both paths restore original
//! atoms and the AtomField semantic zero policy once per final coefficient.
//! Other functions keep the generic path. Original input poles remain caller-owned.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock};

use symbolica::{
    atom::{Atom, AtomCore, AtomView, Symbol},
    coefficient::CoefficientView,
    domains::{
        Ring,
        algebraic::{AlgebraicExtension, AlgebraicNumber},
        atom::AtomField,
        rational_polynomial::{RationalPolynomial, RationalPolynomialField},
    },
    poly::{
        PolyVariable,
        polynomial::{MultivariatePolynomial, PolynomialRing},
    },
    prelude::Q,
};

use crate::scalar_numerator::service::PreparedScalarProducts;

#[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
use super::rejection::{self, RejectionReason, RejectionStage, ShapeCounts};

// The feature-off expansion is exactly the original Option expression.
#[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
macro_rules! observed_option {
    ($value:expr, $reason:ident, $stage:ident) => {{
        let value = $value;
        if value.is_none() {
            rejection::record(RejectionReason::$reason, RejectionStage::$stage);
        }
        value
    }};
}

#[cfg(not(any(test, feature = "weighted-lowering-diagnostics")))]
macro_rules! observed_option {
    ($value:expr, $reason:ident, $stage:ident) => {
        $value
    };
}

type Gaussian = AlgebraicExtension<Q>;
type Coefficient = RationalPolynomial<Gaussian, u32>;
type CoefficientField = RationalPolynomialField<Gaussian, u32>;
type Polynomial<R = CoefficientField> = MultivariatePolynomial<R, u32>;
type OpaqueCoefficientRing = PolynomialRing<Gaussian, u32>;

// complex(Q) internally obtains the imaginary-unit symbol. Do this once,
// never while visiting atoms or multiplying polynomials.
static GAUSSIAN: LazyLock<Gaussian> = LazyLock::new(|| AlgebraicExtension::complex(Q));

const MAX_NODES: usize = 32_768;
const MAX_VARIABLES: usize = 32;
const MAX_DEPTH: usize = 128;
const MAX_POWER: u64 = 64;
const MAX_SUPPORT: usize = 8_192;
// Only opaque polynomial admission permits a larger conservative estimate.
// A conversion/operation may temporarily represent this many formal terms;
// actual coefficient and outer support must still pass MAX_SUPPORT before
// further folding. Strict rational arithmetic retains its old shape budget.
const MAX_OPAQUE_SHAPE_SUPPORT: usize = 32_768;
const MAX_PAIR_WORK: usize = 524_288;
const MAX_DEGREE: usize = 256;

#[derive(Clone)]
struct Shape<const SUPPORT_LIMIT: usize = MAX_SUPPORT> {
    numerator: usize,
    denominator: usize,
    numerator_degree: usize,
    denominator_degree: usize,
    // Exact structural factors of this representation's denominator. None
    // means unknown, not one. Only polynomial inverse bases enter this map;
    // no Atom arithmetic, callback, factorization or identity test is used.
    denominator_factors: Option<BTreeMap<Atom, u64>>,
}
impl<const SUPPORT_LIMIT: usize> Shape<SUPPORT_LIMIT> {
    fn leaf(variable: bool) -> Self {
        Self {
            numerator: 1,
            denominator: 1,
            numerator_degree: usize::from(variable),
            denominator_degree: 0,
            denominator_factors: Some(BTreeMap::new()),
        }
    }
    fn admissible(self) -> Option<Self> {
        let admissible = self.numerator <= SUPPORT_LIMIT
            && self.denominator <= SUPPORT_LIMIT
            && self.numerator_degree <= MAX_DEGREE
            && self.denominator_degree <= MAX_DEGREE;
        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
        if !admissible && rejection::recording() {
            let (reason, observed, limit) = if self.numerator > SUPPORT_LIMIT {
                (
                    RejectionReason::NumeratorSupport,
                    self.numerator,
                    SUPPORT_LIMIT,
                )
            } else if self.denominator > SUPPORT_LIMIT {
                (
                    RejectionReason::DenominatorSupport,
                    self.denominator,
                    SUPPORT_LIMIT,
                )
            } else if self.numerator_degree > MAX_DEGREE {
                (
                    RejectionReason::NumeratorDegree,
                    self.numerator_degree,
                    MAX_DEGREE,
                )
            } else {
                (
                    RejectionReason::DenominatorDegree,
                    self.denominator_degree,
                    MAX_DEGREE,
                )
            };
            rejection::record_counts(
                reason,
                RejectionStage::Admission,
                Some(observed),
                Some(limit),
                Some(ShapeCounts {
                    numerator: self.numerator,
                    denominator: self.denominator,
                    numerator_degree: self.numerator_degree,
                    denominator_degree: self.denominator_degree,
                }),
            );
        }
        admissible.then_some(self)
    }
    #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
    fn denominator_counts(&self, other: &Self) -> rejection::DenominatorCounts {
        use rejection::DenominatorRelation;
        let (Some(left), Some(right)) = (&self.denominator_factors, &other.denominator_factors)
        else {
            return rejection::DenominatorCounts {
                relation: DenominatorRelation::Unknown,
                left_factors: self.denominator_factors.as_ref().map_or(0, BTreeMap::len),
                right_factors: other.denominator_factors.as_ref().map_or(0, BTreeMap::len),
                shared_factors: 0,
            };
        };
        let shared_factors = left.keys().filter(|key| right.contains_key(*key)).count();
        let left_divides = left
            .iter()
            .all(|(key, power)| right.get(key).is_some_and(|p| p >= power));
        let right_divides = right
            .iter()
            .all(|(key, power)| left.get(key).is_some_and(|p| p >= power));
        let relation = match (left_divides, right_divides, shared_factors) {
            (true, true, _) => DenominatorRelation::Equal,
            (true, false, _) => DenominatorRelation::LeftDividesRight,
            (false, true, _) => DenominatorRelation::RightDividesLeft,
            (_, _, 0) => DenominatorRelation::Disjoint,
            _ => DenominatorRelation::Overlap,
        };
        rejection::DenominatorCounts {
            relation,
            left_factors: left.len(),
            right_factors: right.len(),
            shared_factors,
        }
    }
    #[inline]
    fn add(self, other: Self, share_denominator: bool) -> Option<Self> {
        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
        let observation = rejection::ShapeObservation::new(RejectionStage::ShapeAdd, || {
            Some(self.denominator_counts(&other))
        });
        let result = self.add_inner(other, share_denominator);
        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
        observation.finish(result.is_none());
        result
    }
    fn add_inner(self, other: Self, share_denominator: bool) -> Option<Self> {
        // Repeated tensor coefficients often have the same dimension
        // denominator. Cross-multiplying its support on every addition can
        // reject a small polynomial as q^N. Equal structural factor maps prove
        // a common denominator without asserting any spectator identities.
        if share_denominator
            && self.denominator_factors.is_some()
            && self.denominator_factors == other.denominator_factors
        {
            return Self {
                numerator: self.numerator.checked_add(other.numerator)?,
                denominator: self.denominator.max(other.denominator),
                numerator_degree: self.numerator_degree.max(other.numerator_degree),
                denominator_degree: self.denominator_degree.max(other.denominator_degree),
                denominator_factors: self.denominator_factors,
            }
            .admissible();
        }
        Self {
            numerator: self
                .numerator
                .checked_mul(other.denominator)?
                .checked_add(other.numerator.checked_mul(self.denominator)?)?,
            denominator: self.denominator.checked_mul(other.denominator)?,
            numerator_degree: self
                .numerator_degree
                .checked_add(other.denominator_degree)?
                .max(
                    other
                        .numerator_degree
                        .checked_add(self.denominator_degree)?,
                ),
            denominator_degree: self
                .denominator_degree
                .checked_add(other.denominator_degree)?,
            denominator_factors: Self::product_denominators(
                self.denominator_factors,
                other.denominator_factors,
            ),
        }
        .admissible()
    }
    fn product_denominators(
        left: Option<BTreeMap<Atom, u64>>,
        right: Option<BTreeMap<Atom, u64>>,
    ) -> Option<BTreeMap<Atom, u64>> {
        let mut left = left?;
        for (factor, power) in right? {
            let entry = left.entry(factor).or_default();
            *entry = entry.checked_add(power)?;
        }
        Some(left)
    }
    #[inline]
    fn multiply(self, other: Self) -> Option<Self> {
        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
        let observation = rejection::ShapeObservation::new(RejectionStage::ShapeMultiply, || {
            Some(self.denominator_counts(&other))
        });
        let result = self.multiply_inner(other);
        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
        observation.finish(result.is_none());
        result
    }
    fn multiply_inner(self, other: Self) -> Option<Self> {
        Self {
            numerator: self.numerator.checked_mul(other.numerator)?,
            denominator: self.denominator.checked_mul(other.denominator)?,
            numerator_degree: self.numerator_degree.checked_add(other.numerator_degree)?,
            denominator_degree: self
                .denominator_degree
                .checked_add(other.denominator_degree)?,
            denominator_factors: Self::product_denominators(
                self.denominator_factors,
                other.denominator_factors,
            ),
        }
        .admissible()
    }
    #[inline]
    fn power(self, exponent: i64, base: AtomView<'_>) -> Option<Self> {
        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
        let observation = rejection::ShapeObservation::new(RejectionStage::ShapePower, || None);
        let result = self.power_inner(exponent, base);
        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
        observation.finish(result.is_none());
        result
    }
    fn power_inner(mut self, exponent: i64, base: AtomView<'_>) -> Option<Self> {
        let magnitude = exponent.unsigned_abs();
        if magnitude > MAX_POWER {
            #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
            rejection::record_counts(
                RejectionReason::PowerLimit,
                RejectionStage::ShapePower,
                usize::try_from(magnitude).ok(),
                Some(MAX_POWER as usize),
                None,
            );
            return None;
        }
        let denominator_factors = if exponent == 0 {
            Some(BTreeMap::new())
        } else if exponent < 0 {
            // Inverting a rational base exchanges its numerator/denominator.
            // Only a polynomial base has its numerator available as an exact
            // structural key. Other inverses keep the conservative estimate.
            self.denominator_factors
                .as_ref()
                .is_some_and(BTreeMap::is_empty)
                .then(|| BTreeMap::from([(base.to_owned(), magnitude)]))
        } else {
            self.denominator_factors.and_then(|factors| {
                factors
                    .into_iter()
                    .map(|(factor, power)| power.checked_mul(magnitude).map(|p| (factor, p)))
                    .collect()
            })
        };
        if exponent < 0 {
            std::mem::swap(&mut self.numerator, &mut self.denominator);
            std::mem::swap(&mut self.numerator_degree, &mut self.denominator_degree);
        }
        Self {
            numerator: self.numerator.checked_pow(magnitude as u32)?,
            denominator: self.denominator.checked_pow(magnitude as u32)?,
            numerator_degree: self.numerator_degree.checked_mul(magnitude as usize)?,
            denominator_degree: self.denominator_degree.checked_mul(magnitude as usize)?,
            denominator_factors,
        }
        .admissible()
    }
}

enum Plan {
    Scalar(Atom),
    Coordinate(usize),
    Add(Vec<Plan>),
    Mul(Vec<Plan>),
    Pow(Box<Plan>, usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CoefficientPolicy {
    Strict,
    RationalOpaque,
    PolynomialOpaque,
}
impl CoefficientPolicy {
    fn is_opaque(self) -> bool {
        self != Self::Strict
    }
}

struct Admission<'a, const SUPPORT_LIMIT: usize = MAX_SUPPORT> {
    prepared: &'a PreparedScalarProducts,
    heads: BTreeMap<(Symbol, bool), bool>,
    variables: Vec<PolyVariable>,
    visited: usize,
    policy: CoefficientPolicy,
    opaque_heads: BTreeMap<Symbol, bool>,
}
impl<const SUPPORT_LIMIT: usize> Admission<'_, SUPPORT_LIMIT> {
    fn free_symbol(&mut self, symbol: Symbol) -> bool {
        self.admissible_symbol(symbol, false)
    }
    fn scalar_variable(&mut self, symbol: Symbol) -> bool {
        // PI is an exact scalar constant with a registered numerical evaluator.
        // Admit only its variable form, and only under the opaque policy so
        // final semantic zero filtering and coefficient cleanup stay enabled.
        (self.policy.is_opaque() && symbol == Symbol::PI) || self.admissible_symbol(symbol, true)
    }
    fn admissible_symbol(&mut self, symbol: Symbol, variable: bool) -> bool {
        *self.heads.entry((symbol, variable)).or_insert_with(|| {
            !symbol.is_builtin()
                // Scalar/Real/Integer/Positive describe a variable's domain;
                // they do not add polynomial identities. R*'s auxiliary mass
                // carries Scalar. Function behavior and tensor tags remain
                // ineligible, and function heads retain the stricter policy.
                && if variable {
                    !symbol.is_symmetric()
                        && !symbol.is_antisymmetric()
                        && !symbol.is_cyclesymmetric()
                        && !symbol.is_linear()
                        && !symbol.is_flat()
                        && symbol.get_tags().is_empty()
                } else {
                    !symbol.has_attributes()
                }
                && symbol.get_normalization_function().is_none()
                && symbol.get_evaluation_info().is_none()
                && symbol.get_series_function().is_none()
                && symbol.get_derivative_function().is_none()
        })
    }
    fn visit(&mut self, depth: usize) -> Option<()> {
        self.visited =
            observed_option!(self.visited.checked_add(1), ArithmeticOverflow, Admission)?;
        if depth > MAX_DEPTH || self.visited > MAX_NODES {
            #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
            {
                let (reason, observed, limit) = if depth > MAX_DEPTH {
                    (RejectionReason::DepthLimit, depth, MAX_DEPTH)
                } else {
                    (RejectionReason::NodeLimit, self.visited, MAX_NODES)
                };
                rejection::record_counts(
                    reason,
                    RejectionStage::Admission,
                    Some(observed),
                    Some(limit),
                    None,
                );
            }
            return None;
        }
        Some(())
    }
    fn coordinate(&self, view: AtomView<'_>) -> Option<usize> {
        self.prepared
            .scalar_products
            .iter()
            .position(|x| x.as_view() == view)
    }
    // Free function arguments are labels, never arithmetic expressions. This
    // avoids silently identifying f(x*x-1) and f((x-1)*(x+1)) as independent.
    fn label(&mut self, view: AtomView<'_>, depth: usize) -> Option<()> {
        self.visit(depth)?;
        if self.coordinate(view).is_some() {
            return None;
        }
        match view {
            AtomView::Num(number) => matches!(
                number.get_coeff_view(),
                CoefficientView::Natural(..) | CoefficientView::Large(..)
            )
            .then_some(()),
            AtomView::Var(variable) => self.scalar_variable(variable.get_symbol()).then_some(()),
            AtomView::Fun(function) => {
                if !self.free_symbol(function.get_symbol()) {
                    return None;
                }
                for argument in function {
                    self.label(argument, depth + 1)?;
                }
                Some(())
            }
            _ => None,
        }
    }
    // Whole calls are formal coefficient variables. Their arguments are
    // scanned for forbidden dependencies and behavior, but never expanded or
    // inserted individually into the coefficient variable map.
    fn passive_symbol(&mut self, symbol: Symbol) -> bool {
        *self.opaque_heads.entry(symbol).or_insert_with(|| {
            !symbol.is_builtin()
                && symbol.get_normalization_function().is_none()
                && symbol.get_evaluation_info().is_none()
                && symbol.get_series_function().is_none()
                && symbol.get_derivative_function().is_none()
        })
    }
    fn opaque_label(&mut self, view: AtomView<'_>, depth: usize) -> Option<()> {
        self.opaque_contents(view, depth, false)
    }
    // Inside a whole scalar inverse, preserve the ordinary scalar-variable
    // policy. Function arguments retain the original opaque-label policy.
    // No descendant is converted, expanded, or added to the variable map.
    fn opaque_contents(
        &mut self,
        view: AtomView<'_>,
        depth: usize,
        scalar_arithmetic: bool,
    ) -> Option<()> {
        self.visit(depth)?;
        if self.coordinate(view).is_some()
            || self
                .prepared
                .loop_momenta
                .iter()
                .any(|momentum| momentum.as_view() == view)
        {
            return observed_option!(None, HiddenCoordinateOrLoopMomentum, Admission);
        }
        match view {
            AtomView::Num(number) => observed_option!(
                matches!(
                    number.get_coeff_view(),
                    CoefficientView::Natural(..) | CoefficientView::Large(..)
                )
                .then_some(()),
                NumericKind,
                Admission
            ),
            AtomView::Var(variable) => {
                let symbol = variable.get_symbol();
                observed_option!(
                    (if scalar_arithmetic {
                        self.scalar_variable(symbol)
                    } else {
                        symbol == Symbol::PI || self.passive_symbol(symbol)
                    })
                    .then_some(()),
                    SymbolPolicy,
                    Admission
                )
            }
            AtomView::Fun(function) => {
                if !self.passive_symbol(function.get_symbol()) {
                    return observed_option!(None, SymbolPolicy, Admission);
                }
                for argument in function {
                    self.opaque_label(argument, depth + 1)?;
                }
                Some(())
            }
            AtomView::Add(sum) => {
                for term in sum {
                    self.opaque_contents(term, depth + 1, scalar_arithmetic)?;
                }
                Some(())
            }
            AtomView::Mul(product) => {
                for factor in product {
                    self.opaque_contents(factor, depth + 1, scalar_arithmetic)?;
                }
                Some(())
            }
            AtomView::Pow(power) => {
                let exponent = observed_option!(
                    i64::try_from(power.get_exp()).ok(),
                    PowerExponentConversion,
                    Admission
                )?;
                if exponent.unsigned_abs() > MAX_POWER {
                    #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
                    rejection::record_counts(
                        RejectionReason::PowerLimit,
                        RejectionStage::Admission,
                        usize::try_from(exponent.unsigned_abs()).ok(),
                        Some(MAX_POWER as usize),
                        None,
                    );
                    return None;
                }
                self.opaque_contents(power.get_base(), depth + 1, scalar_arithmetic)
            }
        }
    }
    fn variable(&mut self, variable: PolyVariable) -> Option<()> {
        if !self.variables.contains(&variable) {
            if self.variables.len() == MAX_VARIABLES {
                #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
                rejection::record_counts(
                    RejectionReason::VariableLimit,
                    RejectionStage::Admission,
                    Some(self.variables.len() + 1),
                    Some(MAX_VARIABLES),
                    None,
                );
                return None;
            }
            self.variables.push(variable);
        }
        Some(())
    }
    fn build(
        &mut self,
        view: AtomView<'_>,
        depth: usize,
    ) -> Option<(Plan, Shape<SUPPORT_LIMIT>, bool)> {
        self.visit(depth)?;
        if let Some(index) = self.coordinate(view) {
            return Some((Plan::Coordinate(index), Shape::leaf(true), true));
        }
        let scalar = |shape| (Plan::Scalar(view.to_owned()), shape, false);
        match view {
            AtomView::Num(number) => observed_option!(
                matches!(
                    number.get_coeff_view(),
                    CoefficientView::Natural(..) | CoefficientView::Large(..)
                )
                .then(|| scalar(Shape::leaf(false))),
                NumericKind,
                Admission
            ),
            AtomView::Var(variable) => {
                if !self.scalar_variable(variable.get_symbol()) {
                    return observed_option!(None, SymbolPolicy, Admission);
                }
                self.variable(PolyVariable::Symbol(variable.get_symbol()))?;
                Some(scalar(Shape::leaf(true)))
            }
            AtomView::Fun(function) => {
                if self.policy.is_opaque() {
                    self.opaque_label(view, depth + 1)?;
                } else {
                    self.label(view, depth + 1)?;
                }
                self.variable(PolyVariable::Function(
                    function.get_symbol(),
                    view.to_owned(),
                ))?;
                Some(scalar(Shape::leaf(true)))
            }
            AtomView::Add(sum) => {
                let mut plans = Vec::with_capacity(sum.get_nargs());
                let mut shape = None;
                let mut coordinates = false;
                for term in sum {
                    let (plan, next, has_coordinates) = self.build(term, depth + 1)?;
                    shape = Some(match shape {
                        None => next,
                        Some(old) => Shape::add(old, next, self.policy.is_opaque())?,
                    });
                    coordinates |= has_coordinates;
                    plans.push(plan);
                }
                let shape = shape.unwrap_or(Shape::leaf(false));
                Some(if coordinates {
                    (Plan::Add(plans), shape, true)
                } else {
                    scalar(shape)
                })
            }
            AtomView::Mul(product) => {
                let mut plans = Vec::with_capacity(product.get_nargs());
                let mut shape = Shape::leaf(false);
                let mut coordinates = false;
                for factor in product {
                    let (plan, next, has_coordinates) = self.build(factor, depth + 1)?;
                    shape = shape.multiply(next)?;
                    coordinates |= has_coordinates;
                    plans.push(plan);
                }
                Some(if coordinates {
                    (Plan::Mul(plans), shape, true)
                } else {
                    scalar(shape)
                })
            }
            AtomView::Pow(power) => {
                let exponent = observed_option!(
                    i64::try_from(power.get_exp()).ok(),
                    PowerExponentConversion,
                    Admission
                )?;
                if self.policy == CoefficientPolicy::PolynomialOpaque && exponent < 0 {
                    // Validate the complete normalized power before treating
                    // it as one formal coefficient variable. In particular,
                    // a coordinate hidden anywhere in the denominator cannot
                    // become a spectator, nor can a callback or floating value.
                    self.opaque_contents(view, depth + 1, true)?;
                    self.variable(PolyVariable::Power(view.to_owned()))?;
                    return Some(scalar(Shape::leaf(true)));
                }
                let (base, shape, coordinates) = self.build(power.get_base(), depth + 1)?;
                let shape = shape.power(exponent, power.get_base())?;
                if !coordinates {
                    return Some(scalar(shape));
                }
                let exponent = observed_option!(
                    usize::try_from(exponent).ok(),
                    NegativeCoordinatePower,
                    Admission
                )?;
                Some((Plan::Pow(Box::new(base), exponent), shape, true))
            }
        }
    }
}

// Only scalar conversion differs between the two rings. The outer AST fold,
// coordinate arithmetic, cache lifetime and resource checks remain shared.
trait ScalarCoefficientRing: Ring {
    fn convert(atom: &Atom, variables: &Arc<Vec<PolyVariable>>) -> Option<Self::Element>;
    fn expression(value: &Self::Element) -> Atom;
    fn excess_coefficient_support(_polynomial: &Polynomial<Self>) -> Option<usize> {
        None
    }
}

impl ScalarCoefficientRing for CoefficientField {
    fn convert(atom: &Atom, variables: &Arc<Vec<PolyVariable>>) -> Option<Coefficient> {
        let value: Coefficient = observed_option!(
            atom.try_to_rational_polynomial(&*GAUSSIAN, &*GAUSSIAN, variables.clone())
                .ok(),
            ScalarConversion,
            ScalarConversion
        )?;
        // Conversion may auto-promote unknown expressions. Such expressions
        // must never become extra integral coordinates or hidden spectators.
        if value.numerator.variables().as_ref() != variables.as_ref()
            || value.denominator.variables().as_ref() != variables.as_ref()
        {
            return observed_option!(None, CoefficientVariableMap, ScalarConversion);
        }
        if value.numerator.nterms() > MAX_SUPPORT || value.denominator.nterms() > MAX_SUPPORT {
            #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
            rejection::record_counts(
                RejectionReason::CoefficientSupport,
                RejectionStage::ScalarConversion,
                Some(value.numerator.nterms().max(value.denominator.nterms())),
                Some(MAX_SUPPORT),
                None,
            );
            return None;
        }
        Some(value)
    }
    fn expression(value: &Coefficient) -> Atom {
        value.to_expression_with_coeff_map(|_, value, out| *out = gaussian_atom(value))
    }
}

impl ScalarCoefficientRing for OpaqueCoefficientRing {
    fn convert(
        atom: &Atom,
        variables: &Arc<Vec<PolyVariable>>,
    ) -> Option<MultivariatePolynomial<Gaussian, u32>> {
        let value = observed_option!(
            atom.try_to_polynomial::<Gaussian, u32>(&*GAUSSIAN, Some(variables.clone()))
                .ok(),
            ScalarConversion,
            ScalarConversion
        )?;
        // The converter may auto-promote unsupported expressions. Even unused
        // extra variables are forbidden; only the scanner's exact map is valid.
        if value.variables().as_ref() != variables.as_ref() {
            return observed_option!(None, CoefficientVariableMap, ScalarConversion);
        }
        if value.nterms() > MAX_SUPPORT {
            #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
            rejection::record_counts(
                RejectionReason::CoefficientSupport,
                RejectionStage::ScalarConversion,
                Some(value.nterms()),
                Some(MAX_SUPPORT),
                None,
            );
            return None;
        }
        Some(value)
    }
    fn expression(value: &MultivariatePolynomial<Gaussian, u32>) -> Atom {
        value.to_expression_with_coeff_map(|_, value, out| *out = gaussian_atom(value))
    }
    fn excess_coefficient_support(polynomial: &Polynomial<Self>) -> Option<usize> {
        // O(1) term-count lookup per outer coefficient, without Atom scans,
        // statistical zero tests or coefficient arithmetic.
        polynomial
            .into_iter()
            .map(|term| term.coefficient.nterms())
            .find(|&terms| terms > MAX_SUPPORT)
    }
}

struct Collector<R: ScalarCoefficientRing = CoefficientField> {
    prototype: Polynomial<R>,
    coefficient_variables: Arc<Vec<PolyVariable>>,
    scalar_cache: HashMap<Atom, R::Element>,
    pair_work: usize,
}
impl<R: ScalarCoefficientRing> Collector<R> {
    fn scalar(&mut self, atom: &Atom) -> Option<R::Element> {
        if let Some(value) = self.scalar_cache.get(atom) {
            return Some(value.clone());
        }
        let value = R::convert(atom, &self.coefficient_variables)?;
        self.scalar_cache.insert(atom.clone(), value.clone());
        Some(value)
    }
    fn multiply(&mut self, left: &Polynomial<R>, right: &Polynomial<R>) -> Option<Polynomial<R>> {
        self.pair_work = observed_option!(
            self.pair_work.checked_add(observed_option!(
                left.nterms().checked_mul(right.nterms()),
                ArithmeticOverflow,
                PolynomialMultiply
            )?),
            ArithmeticOverflow,
            PolynomialMultiply
        )?;
        if self.pair_work > MAX_PAIR_WORK {
            #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
            rejection::record_counts(
                RejectionReason::PairWork,
                RejectionStage::PolynomialMultiply,
                Some(self.pair_work),
                Some(MAX_PAIR_WORK),
                None,
            );
            return None;
        }
        let value = left * right;
        if value.nterms() > MAX_SUPPORT {
            #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
            rejection::record_counts(
                RejectionReason::PolynomialSupport,
                RejectionStage::PolynomialMultiply,
                Some(value.nterms()),
                Some(MAX_SUPPORT),
                None,
            );
            return None;
        }
        if let Some(_observed) = R::excess_coefficient_support(&value) {
            #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
            rejection::record_counts(
                RejectionReason::CoefficientSupport,
                RejectionStage::PolynomialMultiply,
                Some(_observed),
                Some(MAX_SUPPORT),
                None,
            );
            return None;
        }
        Some(value)
    }
    fn evaluate(&mut self, plan: &Plan) -> Option<Polynomial<R>> {
        match plan {
            Plan::Scalar(atom) => {
                let value = self.scalar(atom)?;
                Some(self.prototype.constant(value))
            }
            Plan::Coordinate(index) => {
                let mut exponents = vec![0; self.prototype.nvars()];
                exponents[*index] = 1;
                Some(
                    self.prototype
                        .monomial(self.prototype.ring().one(), exponents),
                )
            }
            Plan::Add(terms) => {
                let mut result = self.prototype.clone();
                for term in terms {
                    let next = self.evaluate(term)?;
                    result = &result + &next;
                    if result.nterms() > MAX_SUPPORT {
                        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
                        rejection::record_counts(
                            RejectionReason::PolynomialSupport,
                            RejectionStage::PolynomialAdd,
                            Some(result.nterms()),
                            Some(MAX_SUPPORT),
                            None,
                        );
                        return None;
                    }
                    if let Some(_observed) = R::excess_coefficient_support(&result) {
                        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
                        rejection::record_counts(
                            RejectionReason::CoefficientSupport,
                            RejectionStage::PolynomialAdd,
                            Some(_observed),
                            Some(MAX_SUPPORT),
                            None,
                        );
                        return None;
                    }
                }
                Some(result)
            }
            Plan::Mul(factors) => {
                let mut result = self.prototype.one();
                for factor in factors {
                    let next = self.evaluate(factor)?;
                    result = self.multiply(&result, &next)?;
                }
                Some(result)
            }
            Plan::Pow(base, exponent) => {
                let mut base = self.evaluate(base)?;
                let mut exponent = *exponent;
                let mut result = self.prototype.one();
                while exponent != 0 {
                    if exponent & 1 != 0 {
                        result = self.multiply(&result, &base)?;
                    }
                    exponent >>= 1;
                    if exponent != 0 {
                        base = self.multiply(&base, &base)?;
                    }
                }
                Some(result)
            }
        }
    }
}

fn gaussian_atom(value: &AlgebraicNumber<Q>) -> Atom {
    let mut result = Atom::Zero;
    for term in value.poly() {
        let coefficient = Atom::num(term.coefficient.clone());
        match term.exponents[0] {
            0 => result += coefficient,
            1 => result += coefficient * Atom::i(),
            _ => unreachable!("Q(i) element was not reduced modulo i^2+1"),
        }
    }
    result
}

/// `Some` certifies canonical rational coefficients over the admitted formal
/// spectator field; callers may skip subsequent collect_factors/together.
/// `None` is an optimization miss and MUST retain the unchanged generic lane.
/// Call under the caller's `native` resource/panic wrapper.
pub(super) fn collect(
    prepared: &PreparedScalarProducts,
    expression: &Atom,
) -> Option<MultivariatePolynomial<AtomField, u32>> {
    collect_with_policy::<MAX_SUPPORT>(prepared, expression, CoefficientPolicy::Strict)
}

/// Formal function calls may carry tensor metadata and arithmetic arguments.
/// The returned coefficients are semantically zero-filtered, but MUST retain
/// the caller's original collect_factors/together path. In particular, do not
/// mark this lane canonical_coefficients=true.
pub(super) fn collect_opaque(
    prepared: &PreparedScalarProducts,
    expression: &Atom,
) -> Option<MultivariatePolynomial<AtomField, u32>> {
    // Preserve the established rational opaque arithmetic for its cheap cases.
    // Its optimization miss must not become the polynomial fallback's recorded
    // refusal, nor incur the polynomial ring's extra coefficient scans.
    if let Some(polynomial) =
        collect_with_policy::<MAX_SUPPORT>(prepared, expression, CoefficientPolicy::RationalOpaque)
    {
        return Some(polynomial);
    }
    #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
    let _attempt = rejection::Attempt::new();
    collect_with_policy::<MAX_OPAQUE_SHAPE_SUPPORT>(
        prepared,
        expression,
        CoefficientPolicy::PolynomialOpaque,
    )
}

fn collect_with_policy<const SUPPORT_LIMIT: usize>(
    prepared: &PreparedScalarProducts,
    expression: &Atom,
    policy: CoefficientPolicy,
) -> Option<MultivariatePolynomial<AtomField, u32>> {
    // The diagnostic contract accounts for the existing collection algorithm.
    if prepared.limits.diagnostics_enabled || prepared.limits.exact_algebra.diagnostics_enabled {
        return observed_option!(None, DiagnosticLimits, Admission);
    }
    if prepared.scalar_products.len() != prepared.scalar_product_variables.len()
        || !prepared
            .scalar_product_variables
            .iter()
            .zip(&prepared.scalar_products)
            .all(|(variable, atom)| variable == atom)
    {
        return observed_option!(None, PreparedCoordinateMap, Admission);
    }
    let mut admission = Admission::<SUPPORT_LIMIT> {
        prepared,
        heads: BTreeMap::new(),
        variables: Vec::new(),
        visited: 0,
        policy,
        opaque_heads: BTreeMap::new(),
    };
    let (plan, _, _) = admission.build(expression.as_view(), 0)?;
    if policy == CoefficientPolicy::PolynomialOpaque {
        finish_collection(
            prepared,
            plan,
            admission.variables,
            OpaqueCoefficientRing::new(GAUSSIAN.clone()),
            true,
        )
    } else {
        finish_collection(
            prepared,
            plan,
            admission.variables,
            CoefficientField::new(GAUSSIAN.clone()),
            policy.is_opaque(),
        )
    }
}

fn finish_collection<R: ScalarCoefficientRing>(
    prepared: &PreparedScalarProducts,
    plan: Plan,
    coefficient_variables: Vec<PolyVariable>,
    ring: R,
    opaque_coefficients: bool,
) -> Option<MultivariatePolynomial<AtomField, u32>> {
    let mut collector = Collector {
        prototype: Polynomial::new(&ring, None, prepared.scalar_product_variables.clone()),
        coefficient_variables: Arc::new(coefficient_variables),
        scalar_cache: HashMap::new(),
        pair_work: 0,
    };
    let polynomial = collector.evaluate(&plan)?;
    if polynomial.variables().as_ref() != prepared.scalar_product_variables.as_ref() {
        return observed_option!(None, OutputCoordinateMap, Output);
    }
    if let Some(_observed) = R::excess_coefficient_support(&polynomial) {
        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
        rejection::record_counts(
            RejectionReason::CoefficientSupport,
            RejectionStage::Output,
            Some(_observed),
            Some(MAX_SUPPORT),
            None,
        );
        return None;
    }
    // Arithmetic is finished. Strict coefficients are canonical rational;
    // opaque function calls and inverse atoms may hide identities.
    // map_coeff applies the original semantic zero policy ONCE per rebuilt
    // coefficient, before polynomial limits and checked integral-key shifts.
    // No AtomField arithmetic is performed by this collector.
    let mut output_field = AtomField::new();
    if !opaque_coefficients {
        output_field.statistical_zero_test = false;
    }
    Some(polynomial.map_coeff(R::expression, output_field))
}

#[cfg(test)]
#[path = "exact_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "opaque_tests.rs"]
mod opaque_tests;
