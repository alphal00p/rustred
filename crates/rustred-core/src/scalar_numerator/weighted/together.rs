//! `together()` of one lowering weight: the same Atom as Symbolica's, without
//! its quadratic cost on large weights.
//!
//! Symbolica writes a weight over a common denominator by converting it to a
//! factorized rational polynomial: a product factor by factor, a sum one term
//! at a time. Every function call met for the first time (a spectator such as
//! a Dirac matrix or a metric) extends the variable map and is unified with
//! the accumulated value, which is quadratic in the number of variables; and
//! every term is added to the accumulated numerator, which is copied (and
//! divided by each denominator factor) at each addition, which is quadratic in
//! the number of terms. Weights of tensor-reduced fermion numerators have
//! thousands of terms and hundreds to thousands of such calls.
//!
//! Here the complete variable map is built first: the variables the converter
//! meets in a depth-first walk of the received weight (a function call being
//! one opaque variable; over Q(i) also the imaginary unit, which the converter
//! adds where it first inverts a denominator that splits over the Gaussian
//! rationals, such as d^2+1), in the order `together` returns them: called
//! without a map, the converter sorts the map it built and renormalizes the
//! result (Symbolica since bafc1e22), and the normalization below depends on
//! the variable order. The weight, a product of collected
//! factors, is then converted factor by factor as Symbolica does, with three
//! kinds of factors:
//! - negative powers: converted by Symbolica (inverted and factored),
//! - numbers, symbols, calls and their powers: one monomial,
//! - a sum (or a positive power of one) without a negative power inside:
//!   multiplied out in a sparse monomial form, equal monomials merged, and
//!   written once as one polynomial in the complete map (no `expand()` of the
//!   weight, no term-by-term sum),
//! - a sum with negative powers inside: expanded, its terms collected per
//!   product of denominator powers, each collected numerator one polynomial,
//!   multiplied by its converted denominator, the groups added.
//! The factors' rational functions are multiplied, the denominators first and
//! the monomial with the largest sum, so that, as in Symbolica's product, each
//! polynomial factor is divided by the denominator factors on its own. Given its variable order
//! and coefficient field, a factorized rational polynomial is canonical (fully
//! reduced; normalized numerator; irreducible denominator factors with a
//! normalized leading coefficient), so the conversion of an equal expression
//! is the same, and it is written back exactly as `together` writes it.
//!
//! Small weights, anything outside the admitted grammar (exponents that are
//! not integers, numbers that are not exact rationals or complex rationals,
//! built-in symbols and functions) and any conversion error keep Symbolica's
//! own `together`. There is no gate in the number of variables: on the
//! weights of a two-loop electroweak boson call (15 to 23 variables, 1,498
//! weights) this conversion takes 0.72 to 0.89 of Symbolica's time per
//! variable count, on fermion weights with 274 to 2,116 variables 0.1 to 0.3.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use symbolica::atom::{Atom, AtomCore, AtomView};
use symbolica::coefficient::ConvertToRing;
use symbolica::domains::algebraic::{AlgebraicExtension, AlgebraicNumber};
use symbolica::domains::factorized_rational_polynomial::{
    FactorizedRationalPolynomial, FromNumeratorAndFactorizedDenominator,
};
use symbolica::domains::float::{Complex, FloatField};
use symbolica::domains::rational::RationalField;
use symbolica::domains::{EuclideanDomain, Ring};
use symbolica::poly::factor::Factorize;
use symbolica::poly::gcd::PolynomialGCD;
use symbolica::poly::polynomial::MultivariatePolynomial;
use symbolica::prelude::{CoefficientView, PolyVariable, Q, Rational, Z};

/// Below this size (bytes of the received weight) `together` is cheap and is
/// kept as it is.
const MIN_BYTES: usize = 4096;

pub(super) fn together(weight: &Atom) -> Atom {
    if weight.as_view().get_byte_size() < MIN_BYTES {
        return weight.together();
    }
    grouped(weight).unwrap_or_else(|| weight.together())
}

/// `None` (keep `together`) outside the admitted grammar, on a weight without
/// variables, or on any conversion error.
pub(super) fn grouped(weight: &Atom) -> Option<Atom> {
    let mut walk = VariableWalk::default();
    walk.visit(weight.as_view())?;
    if walk.atoms.is_empty() {
        return None;
    }
    // The field is chosen on the received weight, as `together` chooses it.
    let complex = weight.as_view().has_complex_coefficients();
    let imaginary = if complex {
        walk.imaginary_position()?
    } else {
        None
    };
    let (variables, index) = walk.variables(imaginary);
    if complex {
        let field = AlgebraicExtension::complex(Q);
        let polynomial = convert(weight.as_view(), &index, &variables, &field, &field)?;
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
        let polynomial = convert(weight.as_view(), &index, &variables, &Q, &Z)?;
        let numerator = Atom::num(polynomial.numer_coeff) * polynomial.numerator.to_expression();
        let mut denominator = Atom::num(polynomial.denom_coeff);
        for (factor, exponent) in polynomial.denominators {
            denominator *= factor.to_expression().pow(exponent);
        }
        Some(numerator / denominator)
    }
}

/// Whether `view` is a power with a negative exponent.
fn is_negative_power(view: AtomView) -> bool {
    match view {
        AtomView::Pow(power) => {
            Rational::try_from(power.get_base_exp().1).is_ok_and(|exponent| exponent.is_negative())
        }
        _ => false,
    }
}

/// Whether `view` holds a negative power (function arguments excluded).
fn holds_negative_power(view: AtomView) -> bool {
    match view {
        AtomView::Pow(power) => {
            is_negative_power(view) || holds_negative_power(power.get_base_exp().0)
        }
        AtomView::Mul(product) => product.iter().any(holds_negative_power),
        AtomView::Add(sum) => sum.iter().any(holds_negative_power),
        _ => false,
    }
}

/// The weight's factorized rational polynomial in the complete map: the
/// product of its negative powers (converted by Symbolica), of the polynomial
/// of its other factors without negative powers inside, and of its sums with
/// negative powers inside. `None` on any conversion error or when a factor is
/// not one of the walk's variables.
fn convert<'v, R, RO>(
    weight: AtomView<'v>,
    index: &VariableIndex<'v>,
    variables: &Arc<Vec<PolyVariable>>,
    field: &R,
    out_field: &RO,
) -> Option<FactorizedRationalPolynomial<RO, u32>>
where
    R: EuclideanDomain + ConvertToRing,
    RO: EuclideanDomain + PolynomialGCD<u32>,
    FactorizedRationalPolynomial<RO, u32>: FromNumeratorAndFactorizedDenominator<R, RO, u32>
        + FromNumeratorAndFactorizedDenominator<RO, RO, u32>,
    MultivariatePolynomial<RO, u32>: Factorize,
{
    let factors = match weight {
        AtomView::Mul(product) => product.iter().collect::<Vec<_>>(),
        factor => vec![factor],
    };
    let mut denominators = Vec::new();
    let mut fractions = Vec::new();
    let mut coefficient = field.one();
    let mut exponents = Vec::new();
    let mut sums = Vec::new();
    for factor in factors {
        if is_negative_power(factor) {
            denominators.push(factor);
        } else if holds_negative_power(factor) {
            fractions.push(factor);
        } else if !fold_monomial(factor, index, field, &mut coefficient, &mut exponents)? {
            sums.push(Sparse::of(factor, index, field)?);
        }
    }
    normalize_exponents(&mut exponents)?;
    let monomial = Sparse {
        terms: vec![(coefficient, exponents)],
    };
    // The monomial factors go with the largest sum (one product less of the
    // largest polynomial); each sum is then multiplied in as one polynomial,
    // the smallest first, after the denominators: as in Symbolica's product,
    // each factor is divided by the denominator factors on its own.
    sums.sort_by_key(|sum| sum.terms.len());
    match sums.last_mut() {
        Some(largest) => *largest = largest.mul(&monomial, field)?,
        None => sums.push(monomial),
    }
    let mut result = if denominators.is_empty() {
        None
    } else {
        let denominator = Atom::product(denominators)
            .try_to_factorized_rational_polynomial::<R, RO, u32>(field, out_field, variables)
            .ok()?;
        (denominator.get_variables() == variables.as_slice()).then_some(())?;
        Some(denominator)
    };
    for sum in sums {
        let numerator = sum.dense(variables, field);
        let one = numerator.one();
        let factor =
            <FactorizedRationalPolynomial<RO, u32> as FromNumeratorAndFactorizedDenominator<
                R,
                RO,
                u32,
            >>::from_num_den(numerator, vec![(one, 1)], out_field, false);
        result = Some(match result {
            Some(result) => &result * &factor,
            None => factor,
        });
    }
    let mut result = result?;
    for fraction in fractions {
        let fraction = fraction_sum(fraction, index, variables, field, out_field)?;
        result = &result * &fraction;
    }
    (result.get_variables() == variables.as_slice()).then_some(result)
}

/// A factor that is a sum with negative powers inside (or a positive power of
/// one), as Symbolica's converter computes `sum_D D * N_D` with the complete
/// map: the factor is expanded, its terms collected per product of
/// denominator powers `D`, each collected numerator `N_D` is one polynomial,
/// `D` is converted by Symbolica, the two are multiplied and the groups added.
fn fraction_sum<'v, R, RO>(
    factor: AtomView<'v>,
    index: &VariableIndex<'v>,
    variables: &Arc<Vec<PolyVariable>>,
    field: &R,
    out_field: &RO,
) -> Option<FactorizedRationalPolynomial<RO, u32>>
where
    R: EuclideanDomain + ConvertToRing,
    RO: EuclideanDomain + PolynomialGCD<u32>,
    FactorizedRationalPolynomial<RO, u32>: FromNumeratorAndFactorizedDenominator<R, RO, u32>
        + FromNumeratorAndFactorizedDenominator<RO, RO, u32>,
    MultivariatePolynomial<RO, u32>: Factorize,
{
    let expanded = factor.to_owned().expand();
    let terms = match expanded.as_view() {
        AtomView::Add(sum) => sum.iter().collect::<Vec<_>>(),
        term => vec![term],
    };
    let mut groups = BTreeMap::<Atom, Vec<Vec<AtomView>>>::new();
    for term in terms {
        let factors = match term {
            AtomView::Mul(product) => product.iter().collect::<Vec<_>>(),
            factor => vec![factor],
        };
        let (denominator, numerator): (Vec<_>, Vec<_>) = factors
            .into_iter()
            .partition(|factor| is_negative_power(*factor));
        groups
            .entry(Atom::product(denominator))
            .or_default()
            .push(numerator);
    }
    let mut sum = FactorizedRationalPolynomial::<RO, u32>::new(out_field, variables.clone());
    for (denominator, numerators) in &groups {
        let mut numerator = Sparse::zero();
        for factors in numerators {
            let mut coefficient = field.one();
            let mut exponents = Vec::new();
            for factor in factors {
                fold_monomial(*factor, index, field, &mut coefficient, &mut exponents)?
                    .then_some(())?;
            }
            normalize_exponents(&mut exponents)?;
            numerator.terms.push((coefficient, exponents));
        }
        let numerator = numerator.dense(variables, field);
        if numerator.is_zero() {
            continue;
        }
        let one = numerator.one();
        let numerator =
            <FactorizedRationalPolynomial<RO, u32> as FromNumeratorAndFactorizedDenominator<
                R,
                RO,
                u32,
            >>::from_num_den(numerator, vec![(one, 1)], out_field, false);
        let term = if denominator.is_one() {
            numerator
        } else {
            let denominator = denominator
                .try_to_factorized_rational_polynomial::<R, RO, u32>(field, out_field, variables)
                .ok()?;
            (denominator.get_variables() == variables.as_slice()).then_some(())?;
            &denominator * &numerator
        };
        sum = &sum + &term;
    }
    (sum.get_variables() == variables.as_slice()).then_some(sum)
}

/// A polynomial in sparse form: terms of a coefficient and the sorted
/// (variable position, exponent) pairs of its monomial. Sums are merged
/// (equal monomials added, zeros dropped); `dense` writes the rows of the
/// complete map and lets `from_coefficient_list` sort them, exactly the
/// polynomial Symbolica builds for the same expression and map.
struct Sparse<E> {
    terms: Vec<(E, Vec<(u32, u32)>)>,
}

impl<E: Clone> Sparse<E> {
    fn zero() -> Self {
        Sparse { terms: Vec::new() }
    }

    fn one<R: Ring<Element = E>>(field: &R) -> Self {
        Sparse {
            terms: vec![(field.one(), Vec::new())],
        }
    }

    /// Any factor without negative powers: products and sums of monomials,
    /// nonnegative integer powers of sums.
    fn of<'v, R: Ring<Element = E> + ConvertToRing>(
        view: AtomView<'v>,
        index: &VariableIndex<'v>,
        field: &R,
    ) -> Option<Self> {
        match view {
            AtomView::Pow(power)
                if !matches!(power.get_base_exp().0, AtomView::Var(_) | AtomView::Fun(_)) =>
            {
                let (base, exponent) = power.get_base_exp();
                let exponent = natural(exponent)?;
                let base = Self::of(base, index, field)?;
                let mut result = Self::one(field);
                for _ in 0..exponent {
                    result = result.mul(&base, field)?;
                }
                Some(result)
            }
            AtomView::Add(sum) => {
                let mut result = Self::zero();
                for term in sum.iter() {
                    result.terms.extend(Self::of(term, index, field)?.terms);
                }
                result.merge(field);
                Some(result)
            }
            _ => {
                // a monomial: its number and variable factors folded, then
                // the sums among its factors multiplied in, smallest first
                let factors = match view {
                    AtomView::Mul(product) => product.iter().collect::<Vec<_>>(),
                    factor => vec![factor],
                };
                let mut coefficient = field.one();
                let mut exponents = Vec::new();
                let mut sums = Vec::new();
                for factor in factors {
                    if !fold_monomial(factor, index, field, &mut coefficient, &mut exponents)? {
                        sums.push(Self::of(factor, index, field)?);
                    }
                }
                normalize_exponents(&mut exponents)?;
                let mut result = Sparse {
                    terms: vec![(coefficient, exponents)],
                };
                sums.sort_by_key(|sum| sum.terms.len());
                for sum in &sums {
                    result = result.mul(sum, field)?;
                }
                Some(result)
            }
        }
    }

    fn mul<R: Ring<Element = E>>(&self, other: &Self, field: &R) -> Option<Self> {
        let mut terms = Vec::with_capacity(self.terms.len() * other.terms.len());
        for (a, x) in &self.terms {
            for (b, y) in &other.terms {
                let mut coefficient = a.clone();
                field.mul_assign(&mut coefficient, b);
                terms.push((coefficient, merge_exponents(x, y)?));
            }
        }
        let mut result = Sparse { terms };
        // a monomial times a polynomial has distinct monomials
        if self.terms.len() > 1 && other.terms.len() > 1 {
            result.merge(field);
        }
        Some(result)
    }

    /// Add the coefficients of equal monomials and drop zeros.
    fn merge<R: Ring<Element = E>>(&mut self, field: &R) {
        self.terms.sort_unstable_by(|a, b| a.1.cmp(&b.1));
        let mut merged: Vec<(E, Vec<(u32, u32)>)> = Vec::with_capacity(self.terms.len());
        for (coefficient, exponents) in self.terms.drain(..) {
            match merged.last_mut() {
                Some(last) if last.1 == exponents => field.add_assign(&mut last.0, &coefficient),
                _ => merged.push((coefficient, exponents)),
            }
        }
        merged.retain(|(coefficient, _)| !field.is_zero(coefficient));
        self.terms = merged;
    }

    /// The polynomial in the complete map, as Symbolica's bulk converter
    /// builds it: one coefficient and one exponent row per term, then
    /// `from_coefficient_list` (sorted, equal rows merged).
    fn dense<R: Ring<Element = E>>(
        self,
        variables: &Arc<Vec<PolyVariable>>,
        field: &R,
    ) -> MultivariatePolynomial<R, u32> {
        let width = variables.len();
        let mut coefficients = Vec::with_capacity(self.terms.len());
        let mut exponents = vec![0u32; width * self.terms.len()];
        for ((coefficient, monomial), row) in
            self.terms.into_iter().zip(exponents.chunks_mut(width))
        {
            for (position, exponent) in monomial {
                row[position as usize] = exponent;
            }
            coefficients.push(coefficient);
        }
        MultivariatePolynomial::from_coefficient_list(
            coefficients,
            exponents,
            variables.clone(),
            field,
        )
    }
}

/// Fold a factor that is a number, a variable or a nonnegative integer power
/// of a variable into `coefficient` and `exponents`: `Some(true)`;
/// `Some(false)` for any other factor (a sum, a power of a sum); `None` on a
/// number outside the field, a variable outside the map or an exponent that
/// is not a natural number.
fn fold_monomial<'v, R: Ring + ConvertToRing>(
    factor: AtomView<'v>,
    index: &VariableIndex<'v>,
    field: &R,
    coefficient: &mut R::Element,
    exponents: &mut Vec<(u32, u32)>,
) -> Option<bool> {
    match factor {
        AtomView::Num(number) => {
            let number = field
                .try_element_from_coefficient_view(number.get_coeff_view())
                .ok()?;
            field.mul_assign(coefficient, &number);
        }
        AtomView::Var(_) | AtomView::Fun(_) => exponents.push((*index.get(&factor)?, 1)),
        AtomView::Pow(power) => {
            let (base, exponent) = power.get_base_exp();
            if !matches!(base, AtomView::Var(_) | AtomView::Fun(_)) {
                return Some(false);
            }
            exponents.push((*index.get(&base)?, natural(exponent)?));
        }
        AtomView::Mul(_) | AtomView::Add(_) => return Some(false),
    }
    Some(true)
}

/// Sort a monomial's (variable, exponent) pairs by variable, adding the
/// exponents of equal variables and dropping zero exponents.
fn normalize_exponents(exponents: &mut Vec<(u32, u32)>) -> Option<()> {
    exponents.sort_unstable_by_key(|pair| pair.0);
    let mut normalized: Vec<(u32, u32)> = Vec::with_capacity(exponents.len());
    for &(variable, exponent) in exponents.iter() {
        match normalized.last_mut() {
            Some(last) if last.0 == variable => last.1 = last.1.checked_add(exponent)?,
            _ => normalized.push((variable, exponent)),
        }
    }
    normalized.retain(|pair| pair.1 != 0);
    *exponents = normalized;
    Some(())
}

/// A nonnegative integer exponent that fits u32.
fn natural(exponent: AtomView) -> Option<u32> {
    let exponent = Rational::try_from(exponent).ok()?;
    if !exponent.is_integer() || exponent.is_negative() {
        return None;
    }
    u32::try_from(exponent.numerator().to_i64()?).ok()
}

/// The sum of two sorted (variable, exponent) lists; `None` when an exponent
/// overflows (Symbolica's converter refuses that too).
fn merge_exponents(x: &[(u32, u32)], y: &[(u32, u32)]) -> Option<Vec<(u32, u32)>> {
    let mut result = Vec::with_capacity(x.len() + y.len());
    let (mut i, mut j) = (0, 0);
    while i < x.len() && j < y.len() {
        match x[i].0.cmp(&y[j].0) {
            std::cmp::Ordering::Less => {
                result.push(x[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                result.push(y[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                result.push((x[i].0, x[i].1.checked_add(y[j].1)?));
                i += 1;
                j += 1;
            }
        }
    }
    result.extend_from_slice(&x[i..]);
    result.extend_from_slice(&y[j..]);
    Some(result)
}

thread_local! {
    /// Per base of a negative power: whether Symbolica's converter adds the
    /// imaginary unit when it inverts the base over Q(i). The regulator
    /// polynomials recur in every weight of a lowering; the decision depends
    /// on the base alone.
    static SPLITS: std::cell::RefCell<HashMap<Atom, bool, AtomHash>> =
        std::cell::RefCell::new(HashMap::default());
}

/// Whether the converter adds the imaginary unit when it inverts `base` over
/// Q(i) (decided by the converter on `1/base` alone); `None` when that
/// conversion fails.
fn splits_over_gaussian_rationals(base: AtomView) -> Option<bool> {
    let base = base.to_owned();
    if let Some(splits) = SPLITS.with(|cache| cache.borrow().get(&base).copied()) {
        return Some(splits);
    }
    let field = AlgebraicExtension::complex(Q);
    let imaginary = field.poly().get_vars_ref()[0].clone();
    let splits = base
        .pow(Atom::num(-1))
        .try_to_factorized_rational_polynomial::<_, _, u32>(&field, &field, None)
        .ok()?
        .get_variables()
        .contains(&imaginary);
    SPLITS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= 4096 {
            cache.clear();
        }
        cache.insert(base, splits);
    });
    Some(splits)
}

/// FxHash-style hasher for atom views (their bytes): the walk hashes every
/// symbol and call of every weight of at least `MIN_BYTES`.
#[derive(Default)]
struct AtomHasher(u64);

impl Hasher for AtomHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self.add(u64::from_le_bytes(chunk.try_into().expect("8 bytes")));
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            let mut last = [0u8; 8];
            last[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(last));
        }
    }
    fn write_u8(&mut self, value: u8) {
        self.add(u64::from(value));
    }
    fn write_usize(&mut self, value: usize) {
        self.add(value as u64);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

impl AtomHasher {
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

type AtomHash = BuildHasherDefault<AtomHasher>;

/// Position of each variable atom (a symbol or a call) in the complete map.
type VariableIndex<'v> = HashMap<AtomView<'v>, u32, AtomHash>;

/// The variables of the factorized converter, in the order it meets them
/// (sorted afterwards by [`VariableWalk::variables`], as `together` sorts
/// them): first occurrence in a depth-first, left-to-right walk; a symbol or
/// a function call is one variable, an integer power contributes its base.
/// Over Q(i) the converter
/// factors the base of every negative power when it inverts it; the first
/// base whose factors involve the imaginary unit (a base that splits over the
/// Gaussian rationals) adds the unit as a variable right after the variables
/// met so far. The walk records the bases of negative powers with the number
/// of variables met when each is inverted; `imaginary_position` inverts them
/// afterwards in that order. `None` outside the admitted grammar.
#[derive(Default)]
struct VariableWalk<'a> {
    seen: HashSet<AtomView<'a>, AtomHash>,
    /// The variables met, in order (a `Var` or a `Fun` atom each).
    atoms: Vec<AtomView<'a>>,
    /// Negative-power bases already recorded.
    inverted: HashSet<AtomView<'a>, AtomHash>,
    /// Each negative-power base, first occurrence, with the number of
    /// variables met when the converter inverts it.
    negative_bases: Vec<(AtomView<'a>, usize)>,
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
                if variable.get_symbol().is_builtin() {
                    return None;
                }
                if self.seen.insert(view) {
                    self.atoms.push(view);
                }
                Some(())
            }
            AtomView::Fun(function) => {
                if function.get_symbol().is_builtin() {
                    return None;
                }
                if self.seen.insert(view) {
                    self.atoms.push(view);
                }
                Some(())
            }
            AtomView::Pow(power) => {
                let (base, exponent) = power.get_base_exp();
                // a nonzero integer exponent that fits i64
                let negative = match exponent {
                    AtomView::Num(number) => match number.get_coeff_view() {
                        CoefficientView::Natural(numerator, 1, 0, _) if numerator != 0 => {
                            numerator < 0
                        }
                        _ => {
                            let exponent = Rational::try_from(exponent).ok()?;
                            if !exponent.is_integer() || exponent.is_zero() {
                                return None;
                            }
                            exponent.numerator().to_i64()?;
                            exponent.is_negative()
                        }
                    },
                    _ => return None,
                };
                // a negative power of an expression that holds a negative
                // power keeps Symbolica's together: the expansion of a sum
                // would turn 1/(1+1/0) into 0 where together reports the zero
                // denominator
                if negative && holds_negative_power(base) {
                    return None;
                }
                self.visit(base)?;
                if negative && self.inverted.insert(base) {
                    self.negative_bases.push((base, self.atoms.len()));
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

    /// Over Q(i): the position at which the converter adds the imaginary
    /// unit (`Some(None)` when no base splits), decided by the converter
    /// itself on `1/base` alone for the recorded bases in walk order.
    fn imaginary_position(&self) -> Option<Option<usize>> {
        for (base, position) in &self.negative_bases {
            if splits_over_gaussian_rationals(*base)? {
                return Some(Some(*position));
            }
        }
        Some(None)
    }

    /// The complete variable map (with the imaginary unit at `imaginary`)
    /// and the position of each variable atom in it, sorted as `together`
    /// sorts it: the converter called without a map sorts the map it built
    /// (`sort_unstable` when it is not sorted) and renormalizes, so the signs
    /// (and over Q(i) the units) of the numerator and of the denominator
    /// factors are those of the sorted order.
    fn variables(&self, imaginary: Option<usize>) -> (Arc<Vec<PolyVariable>>, VariableIndex<'a>) {
        let unit = || AlgebraicExtension::complex(Q).poly().get_vars_ref()[0].clone();
        let mut variables = Vec::with_capacity(self.atoms.len() + 1);
        let mut positions = Vec::with_capacity(self.atoms.len());
        for (position, atom) in self.atoms.iter().enumerate() {
            if imaginary == Some(position) {
                variables.push(unit());
            }
            positions.push(variables.len());
            variables.push(match atom {
                AtomView::Var(variable) => PolyVariable::Symbol(variable.get_symbol()),
                AtomView::Fun(function) => {
                    PolyVariable::Function(function.get_symbol(), atom.to_owned())
                }
                _ => unreachable!("the walk records only symbols and function calls"),
            });
        }
        if imaginary == Some(self.atoms.len()) {
            variables.push(unit());
        }
        // The variables are distinct: any sort gives Symbolica's order.
        let mut order: Vec<usize> = (0..variables.len()).collect();
        order.sort_unstable_by(|&x, &y| variables[x].cmp(&variables[y]));
        let mut rank = vec![0u32; variables.len()];
        for (sorted, &position) in order.iter().enumerate() {
            rank[position] = sorted as u32;
        }
        let mut index =
            VariableIndex::with_capacity_and_hasher(self.atoms.len(), AtomHash::default());
        for (atom, position) in self.atoms.iter().zip(positions) {
            index.insert(*atom, rank[position]);
        }
        let sorted = order
            .iter()
            .map(|&position| variables[position].clone())
            .collect();
        (Arc::new(sorted), index)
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
                let actual = grouped(&weight).expect("admitted");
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
        // 80 term triples: about 6.9 kB (40 were 3.4 kB with Symbolica's
        // inline small integers, below MIN_BYTES)
        let terms = (0..80)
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
        assert_eq!(grouped(&weight).expect("admitted"), weight.together());
    }

    #[test]
    fn cancellation_to_zero_and_to_a_polynomial() {
        // f(k)*(d-2)/(d-2) - f(k) vanishes only over the common denominator;
        // 120 triples: about 7.2 kB (60 were 3.6 kB, below MIN_BYTES)
        let zero = (0..120)
            .map(|k| format!("f({k})*d*(d-2)^-1 - 2*f({k})*(d-2)^-1 - f({k})"))
            .collect::<Vec<_>>()
            .join("+");
        let zero = parse!(&zero);
        assert!(zero.as_view().get_byte_size() >= MIN_BYTES);
        assert_eq!(grouped(&zero).unwrap(), zero.together());
        assert!(zero.together().is_zero());
        // (d^2-4)/(d-2) = d+2, plus a remainder over (d-2)^2
        let polynomial = (0..60)
            .map(|k| format!("f({k})*(d^2-4)*(d-2)^-1 + g({k})*(d-2)^-2"))
            .collect::<Vec<_>>()
            .join("+");
        let polynomial = parse!(&polynomial);
        assert_eq!(grouped(&polynomial).unwrap(), polynomial.together());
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
            assert!(grouped(&weight).is_none(), "{text}");
        }
    }

    /// The imaginary unit is in the map when the converter adds it (a
    /// negative-power base that splits over Q(i), here met in the middle of
    /// the walk), at its sorted place; and nowhere when no base splits.
    #[test]
    fn imaginary_unit_position_is_symbolica_together() {
        let head = (0..60)
            .map(|k| format!("f({k})*(2*𝑖*d+{k})"))
            .collect::<Vec<_>>()
            .join("+");
        let tail = (60..120)
            .map(|k| format!("g({k})*(d-{k})"))
            .collect::<Vec<_>>()
            .join("+");
        for base in ["d^2+1", "d^2+3*d+1"] {
            let weight = parse!(&format!("({head})*({base})^-1*({tail}) + h(1)*(d-7)^-1"));
            assert_eq!(
                grouped(&weight).expect("admitted"),
                weight.together(),
                "{base}"
            );
            let weight = parse!(&format!("h(2)*({base})^-1*({head})*({tail})"));
            assert_eq!(
                grouped(&weight).expect("admitted"),
                weight.together(),
                "{base}"
            );
        }
    }

    /// Many variables, a large denominator-free part and terms whose
    /// numerators repeat monomials (merged in the polynomial), over Q and
    /// over Q(i), with powers of spectators.
    #[test]
    fn large_polynomial_part_is_symbolica_together() {
        for complex in [false, true] {
            let unit = if complex { "𝑖" } else { "1" };
            let terms = (0..300)
                .map(|k| {
                    format!(
                        "({unit}*{k}+d)*f({})*g({})^2 + 3*f({})*g({})^2 - {k}*f({})*(d-2)^-1 + h({})*(d-2)^-2*(d+5)^-1",
                        k % 150,
                        k % 7,
                        k % 150,
                        k % 7,
                        k % 40,
                        k % 160
                    )
                })
                .collect::<Vec<_>>()
                .join("+");
            let weight = parse!(&terms);
            let expected = weight.together();
            assert_eq!(grouped(&weight).expect("admitted"), expected, "{complex}");
            assert_eq!(together(&weight), expected, "{complex}");
        }
    }

    /// The complete map is the one `together` converts in: Symbolica's
    /// converter, called without a map, sorts the map it built and
    /// renormalizes. Here the walk meets `m` (the factor `m^-2`) first, the
    /// sorted map starts elsewhere; on the larger weight of the same shape
    /// below, the first-occurrence map gave the opposite sign normalization
    /// of the numerator (`7/3*(-N)` against `together`'s `-7/3*N`).
    #[test]
    fn the_variable_map_is_the_sorted_map_of_together() {
        let nested = (0..12)
            .map(|k| format!("f({k})*(d+{k})*(2*m+d)*(m^2-{k}*d) + g({})*(d-2)", k % 5))
            .collect::<Vec<_>>()
            .join("+");
        let fractions = (0..8)
            .map(|k| format!("h({k})*(d-2)^-1 + {k}*h({})*(d+3)^-2*m", k + 8))
            .collect::<Vec<_>>()
            .join("+");
        let weight = parse!(&format!("7/3*m^-2*(d-2)^-1*s(1)*({nested})*({fractions})"));
        let mut walk = VariableWalk::default();
        walk.visit(weight.as_view()).expect("admitted");
        let (variables, index) = walk.variables(None);
        let symbolica = weight
            .try_to_factorized_rational_polynomial::<_, _, u32>(&Q, &Z, None)
            .unwrap();
        assert_ne!(
            walk.atoms[0].to_owned(),
            variables[0].to_atom(),
            "a reordered map"
        );
        assert_eq!(variables.as_slice(), symbolica.get_variables());
        for (atom, position) in &index {
            assert_eq!(atom.to_owned(), variables[*position as usize].to_atom());
        }
        assert_eq!(grouped(&weight).expect("admitted"), weight.together());
    }

    /// The shape of collected lowering weights: a product of denominators
    /// (powers of symbols, of regulator polynomials), spectator calls, sums
    /// without denominators (some nested, some raised to a power) and a sum
    /// with denominators inside; with cancellations between a numerator sum
    /// and a denominator.
    #[test]
    fn collected_products_are_symbolica_together() {
        for complex in [false, true] {
            let unit = if complex { "𝑖" } else { "1" };
            let nested = (0..60)
                .map(|k| {
                    format!(
                        "f({k})*(d+{k})*(2*m+{unit}*d)*(m^2-{k}*d) + g({})*(d-2)",
                        k % 50
                    )
                })
                .collect::<Vec<_>>()
                .join("+");
            let fractions = (0..40)
                .map(|k| format!("h({k})*(d-2)^-1 + {k}*h({})*(d+3)^-2*m", k + 40))
                .collect::<Vec<_>>()
                .join("+");
            for text in [
                format!("m^-1*d^3*(d-4)^-1*(d^2+3*d-1)^-1*s(1)*s(2)*({nested})*(m+d)^2"),
                format!("7/3*m^-2*(d-2)^-1*s(1)*({nested})*({fractions})"),
                // the sum is divisible by d-2: it cancels against the denominator
                format!("(d-2)^-2*s(3)*({nested})*(d^2-4)"),
                format!("({nested})"),
            ] {
                let weight = parse!(&text);
                let expected = weight.together();
                assert_eq!(
                    grouped(&weight).expect("admitted"),
                    expected,
                    "{complex} {text:.60}"
                );
            }
        }
    }
}
