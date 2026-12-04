//! Checked specialization from the indexed field back to its base field.

use symbolica::domains::rational_polynomial::FromNumeratorAndDenominator;
use symbolica::prelude::*;

use crate::algebra::{
    Coefficient, CoefficientPolynomial, validate_coefficient_on_map, validate_polynomial_on_map,
};

use super::context::IndexedCoefficientContext;
use super::error::IndexedAlgebraError;
use super::limits::{
    IndexedAlgebraLimits, ceil_log2, check_limit, estimated_indexed_add, estimated_indexed_mul,
    integer_magnitude_bits, verify_polynomial_execution_envelope,
};
use super::value::{IndexedCoefficient, IndexedPolynomial};

/// Prospective mathematical bounds used immediately by one specialization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SpecializationPreflight {
    output_term_bound: usize,
    output_exponent_entry_bound: usize,
    largest_output_integer_bit_bound: usize,
}

impl IndexedCoefficientContext {
    /// Simultaneously specialize every index of an authenticated polynomial
    /// and project it to the exact base variable map.
    ///
    /// Unlike [`Self::specialize`], this operation performs no rational
    /// normalization: the returned polynomial is the exact mapped condition.
    /// This is the boundary used by domain owners that must retain a
    /// pre-cancellation nonzero condition at a concrete lattice point.
    pub fn specialize_polynomial(
        &self,
        value: &IndexedPolynomial,
        assignment: &[i64],
        limits: IndexedAlgebraLimits,
    ) -> Result<CoefficientPolynomial, IndexedAlgebraError> {
        self.validate_polynomial_with_limits(value, limits.exact_algebra)?;
        self.validate_index_arity(assignment)?;
        let assignment = &assignment[..self.index_count()];
        let preflight =
            self.preflight_specialize_polynomial_raw(value.raw(), assignment, limits)?;
        self.execute_specialize_polynomial_raw(value.raw(), assignment, limits, preflight)
    }

    /// Specialize a polynomial already authenticated by a sealed semantic
    /// owner. Foundry preparation and artifact installation validate their
    /// respective payloads once; subsequent derivation or reduction checks
    /// only the context seal before doing the bounded exact substitution.
    pub(crate) fn specialize_polynomial_sealed(
        &self,
        value: &IndexedPolynomial,
        assignment: &[i64],
        limits: IndexedAlgebraLimits,
    ) -> Result<CoefficientPolynomial, IndexedAlgebraError> {
        self.validate_polynomial_context(value)?;
        self.validate_index_arity(assignment)?;
        let assignment = &assignment[..self.index_count()];
        let preflight =
            self.preflight_specialize_polynomial_raw(value.raw(), assignment, limits)?;
        self.execute_specialize_polynomial_raw(value.raw(), assignment, limits, preflight)
    }

    /// Simultaneously specialize every index and project the result to the
    /// exact base variable map.
    ///
    /// The first return value is the normalized base-field coefficient. The
    /// optional polynomial is the mapped, nonconstant denominator *before*
    /// normalization and cancellation; callers that use the value outside a
    /// known generic domain must retain that polynomial as a nonzero guard.
    /// Constant mapped denominators return `None`.
    pub fn specialize(
        &self,
        value: &IndexedCoefficient,
        assignment: &[i64],
        limits: IndexedAlgebraLimits,
    ) -> Result<(Coefficient, Option<CoefficientPolynomial>), IndexedAlgebraError> {
        self.validate_with_limits(value, limits.exact_algebra)?;
        self.validate_index_arity(assignment)?;
        let assignment = &assignment[..self.index_count()];
        self.specialize_authenticated(value, assignment, limits)
    }

    /// Specialize a coefficient owned by a sealed in-process semantic owner.
    ///
    /// A prior sealed semantic owner, such as foundry preparation or artifact
    /// installation, already authenticated the complete coefficient payload.
    /// This crate-private path checks only the exact context seal, then retains
    /// the same prospective work bounds and output authentication as the
    /// public untrusted-ingress operation.
    pub(crate) fn specialize_sealed(
        &self,
        value: &IndexedCoefficient,
        assignment: &[i64],
        limits: IndexedAlgebraLimits,
    ) -> Result<(Coefficient, Option<CoefficientPolynomial>), IndexedAlgebraError> {
        self.bind_sealed(value)?;
        self.validate_index_arity(assignment)?;
        let assignment = &assignment[..self.index_count()];
        self.specialize_authenticated(value, assignment, limits)
    }

    /// memlow1: [`Self::specialize_sealed`] of the coefficient `numerator /
    /// denominator` held as its two parts (a prepared term's numerator and its
    /// interned denominator): the same checks, the same arithmetic.
    pub(crate) fn specialize_sealed_parts(
        &self,
        numerator: &crate::algebra::IndexedPolynomial,
        denominator: &crate::algebra::IndexedPolynomial,
        assignment: &[i64],
        limits: IndexedAlgebraLimits,
    ) -> Result<(Coefficient, Option<CoefficientPolynomial>), IndexedAlgebraError> {
        if !self.owns_fingerprint(&numerator.context) || !self.owns_fingerprint(&denominator.context) {
            return Err(IndexedAlgebraError::WrongContext);
        }
        self.validate_index_arity(assignment)?;
        let assignment = &assignment[..self.index_count()];
        self.specialize_raw_parts(&numerator.raw, &denominator.raw, assignment, limits)
    }

    fn specialize_authenticated(
        &self,
        value: &IndexedCoefficient,
        assignment: &[i64],
        limits: IndexedAlgebraLimits,
    ) -> Result<(Coefficient, Option<CoefficientPolynomial>), IndexedAlgebraError> {
        self.specialize_raw_parts(&value.raw.numerator, &value.raw.denominator, assignment, limits)
    }

    fn specialize_raw_parts(
        &self,
        raw_numerator: &CoefficientPolynomial,
        raw_denominator: &CoefficientPolynomial,
        assignment: &[i64],
        limits: IndexedAlgebraLimits,
    ) -> Result<(Coefficient, Option<CoefficientPolynomial>), IndexedAlgebraError> {
        let numerator_preflight =
            self.preflight_specialize_polynomial_raw(raw_numerator, assignment, limits)?;
        let denominator_preflight =
            self.preflight_specialize_polynomial_raw(raw_denominator, assignment, limits)?;
        check_coefficient_specialization_normalization_limits(
            raw_numerator,
            raw_denominator,
            numerator_preflight,
            denominator_preflight,
            raw_numerator.is_zero(),
            raw_denominator.is_one(),
            self.base.variables().len(),
            limits,
        )?;
        let numerator = self.execute_specialize_polynomial_raw(
            raw_numerator,
            assignment,
            limits,
            numerator_preflight,
        )?;
        let denominator = self.execute_specialize_polynomial_raw(
            raw_denominator,
            assignment,
            limits,
            denominator_preflight,
        )?;
        if denominator.is_zero() {
            return Err(IndexedAlgebraError::ZeroDenominator);
        }
        let denominator_nonzero = if denominator.is_constant() {
            None
        } else {
            Some(denominator.clone())
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            <Coefficient as FromNumeratorAndDenominator<IntegerRing, IntegerRing, u16>>::from_num_den(
                numerator,
                denominator,
                &Z,
                true,
            )
        }))
        .map_err(|_| {
            IndexedAlgebraError::Symbolica(
                "Symbolica panicked while normalizing a checked coefficient specialization"
                    .to_owned(),
            )
        })?;
        validate_coefficient_on_map(&result, self.base.variables(), limits.exact_algebra)?;
        Ok((result, denominator_nonzero))
    }

    fn preflight_specialize_polynomial_raw(
        &self,
        source: &CoefficientPolynomial,
        assignment: &[i64],
        limits: IndexedAlgebraLimits,
    ) -> Result<SpecializationPreflight, IndexedAlgebraError> {
        check_limit(
            "coefficient specialization output terms",
            source.nterms(),
            limits.exact_algebra.max_polynomial_terms,
            limits.exact_algebra.diagnostics_enabled,
        )?;
        let operations = estimated_indexed_mul(
            "coefficient specialization power operations",
            source.nterms(),
            self.index_count(),
            limits.diagnostics_enabled,
        )?;
        check_limit(
            "coefficient specialization power operations",
            operations,
            limits.max_specialization_power_operations,
            limits.diagnostics_enabled,
        )?;

        let base_count = self.base.variables().len();
        // Preflight every arbitrary-precision power before constructing any
        // output coefficient.  Counting calls alone is insufficient:
        // `value^exponent` can allocate an integer linear in `exponent` bits
        // even when the source polynomial contains only one term.
        let mut largest_term_bits = 0usize;
        // the bit length of every assigned index value, once per call (not once per term)
        let value_bits: Vec<IndexValueBits> =
            assignment.iter().copied().map(IndexValueBits::of).collect();
        for (coefficient, exponents) in source.coefficients.iter().zip(source.exponents_iter()) {
            let requested = specialization_integer_bit_bound_with(
                coefficient,
                exponents,
                base_count,
                &value_bits,
            )?;
            check_limit(
                "coefficient specialization integer bits",
                requested,
                limits.max_specialization_integer_bits,
                limits.diagnostics_enabled,
            )?;
            largest_term_bits = largest_term_bits.max(requested);
        }
        let collision_bits = ceil_log2(source.nterms());
        let collected_bits = largest_term_bits.checked_add(collision_bits).ok_or(
            IndexedAlgebraError::ResourceCountOverflow {
                resource: "coefficient specialization integer bits",
            },
        )?;
        check_limit(
            "coefficient specialization integer bits",
            collected_bits,
            limits.max_specialization_integer_bits,
            limits.diagnostics_enabled,
        )?;
        let output_exponent_entry_bound = estimated_indexed_mul(
            "coefficient specialization output exponent entries",
            source.nterms(),
            base_count,
            limits.diagnostics_enabled || limits.exact_algebra.diagnostics_enabled,
        )?;
        Ok(SpecializationPreflight {
            output_term_bound: source.nterms(),
            output_exponent_entry_bound,
            largest_output_integer_bit_bound: collected_bits,
        })
    }

    fn execute_specialize_polynomial_raw(
        &self,
        source: &CoefficientPolynomial,
        assignment: &[i64],
        limits: IndexedAlgebraLimits,
        preflight: SpecializationPreflight,
    ) -> Result<CoefficientPolynomial, IndexedAlgebraError> {
        let base_count = self.base.variables().len();
        // Thread-owned context: the output and everything derived from it
        // (normalization GCDs, zero loci) never touch the shared template's
        // context and variable-map reference counts (`algebra::thread_owned`).
        let mut result = crate::algebra::thread_owned::zero_with_capacity_thread_owned(
            &self.base.template().numerator,
            source.nterms(),
        );
        for (coefficient, exponents) in source.coefficients.iter().zip(source.exponents_iter()) {
            // engine-specialize: the index powers of a term are multiplied as i128 when the product fits (the usual
            // case: small indices), so the coefficient takes ONE big-integer multiplication instead of one per
            // index; otherwise the previous exact per-index products. The value is the same integer either way.
            let specialized = match small_index_power_product(exponents, base_count, assignment) {
                Some(1) => coefficient.clone(),
                Some(product) => coefficient.clone() * Integer::from(product),
                None => {
                    let mut specialized = coefficient.clone();
                    for (position, value) in assignment.iter().copied().enumerate() {
                        let exponent = exponents[base_count + position];
                        if exponent != 0 {
                            specialized =
                                specialized * Integer::from(value).pow(u64::from(exponent));
                        }
                    }
                    specialized
                }
            };
            result.append_monomial(specialized, &exponents[..base_count]);
        }
        if result.variables().as_ref() != self.base.variables().as_ref() {
            return Err(IndexedAlgebraError::WrongContext);
        }
        verify_polynomial_execution_envelope(
            &result,
            preflight.output_term_bound,
            preflight.output_exponent_entry_bound,
            preflight.largest_output_integer_bit_bound,
            "coefficient specialization",
        )?;
        validate_polynomial_on_map(
            &result,
            self.base.variables(),
            crate::algebra::CoefficientPolynomialPart::Numerator,
            limits.exact_algebra,
        )?;
        Ok(result)
    }
}

impl IndexedCoefficientContext {
    /// Substitute only the selected integral indices, retaining the same
    /// authenticated `K(n)` variable map for every unfixed index.
    ///
    /// The returned polynomial is the exact pre-cancellation denominator
    /// witness.  Foundry refinement owners retain it even when normalization
    /// cancels a common factor from the returned coefficient.
    pub fn specialize_fixed_indices(
        &self,
        value: &IndexedCoefficient,
        fixed: &[(usize, i64)],
        limits: IndexedAlgebraLimits,
    ) -> Result<(IndexedCoefficient, IndexedPolynomial), IndexedAlgebraError> {
        self.validate_with_limits(value, limits.exact_algebra)?;
        self.specialize_fixed_indices_authenticated(value, fixed, limits)
    }

    /// Sealed-owner variant of [`Self::specialize_fixed_indices`].
    pub(crate) fn specialize_fixed_indices_sealed(
        &self,
        value: &IndexedCoefficient,
        fixed: &[(usize, i64)],
        limits: IndexedAlgebraLimits,
    ) -> Result<(IndexedCoefficient, IndexedPolynomial), IndexedAlgebraError> {
        self.bind_sealed(value)?;
        self.specialize_fixed_indices_authenticated(value, fixed, limits)
    }

    /// Partially specialize one retained pre-cancellation polynomial guard.
    pub fn specialize_fixed_polynomial(
        &self,
        value: &IndexedPolynomial,
        fixed: &[(usize, i64)],
        limits: IndexedAlgebraLimits,
    ) -> Result<IndexedPolynomial, IndexedAlgebraError> {
        self.validate_polynomial_with_limits(value, limits.exact_algebra)?;
        self.specialize_fixed_polynomial_authenticated(value, fixed, limits)
    }

    pub(crate) fn specialize_fixed_polynomial_sealed(
        &self,
        value: &IndexedPolynomial,
        fixed: &[(usize, i64)],
        limits: IndexedAlgebraLimits,
    ) -> Result<IndexedPolynomial, IndexedAlgebraError> {
        self.validate_polynomial_context(value)?;
        self.specialize_fixed_polynomial_authenticated(value, fixed, limits)
    }

    fn specialize_fixed_indices_authenticated(
        &self,
        value: &IndexedCoefficient,
        fixed: &[(usize, i64)],
        limits: IndexedAlgebraLimits,
    ) -> Result<(IndexedCoefficient, IndexedPolynomial), IndexedAlgebraError> {
        let fixed = self.canonical_fixed_indices(fixed)?;
        let numerator_preflight =
            self.preflight_fixed_polynomial(&value.raw.numerator, &fixed, limits)?;
        let denominator_preflight =
            self.preflight_fixed_polynomial(&value.raw.denominator, &fixed, limits)?;
        check_coefficient_specialization_normalization_limits(
            &value.raw.numerator,
            &value.raw.denominator,
            numerator_preflight,
            denominator_preflight,
            value.raw.numerator.is_zero(),
            value.raw.denominator.is_one(),
            self.variables.len(),
            limits,
        )?;
        let numerator = self.execute_fixed_polynomial(
            &value.raw.numerator,
            &fixed,
            limits,
            numerator_preflight,
        )?;
        let denominator = self.execute_fixed_polynomial(
            &value.raw.denominator,
            &fixed,
            limits,
            denominator_preflight,
        )?;
        if denominator.is_zero() {
            return Err(IndexedAlgebraError::ZeroDenominator);
        }
        let denominator_guard = IndexedPolynomial {
            raw: denominator.clone(),
            context: self.seal(),
        };
        let raw = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // IndexedCoefficient is already canonical. Empty substitution is
            // identity and preserves coprimality; nonempty specialization can
            // create common factors and must still normalize them.
            <Coefficient as FromNumeratorAndDenominator<IntegerRing, IntegerRing, u16>>::from_num_den(
                numerator,
                denominator,
                &Z,
                !fixed.is_empty(),
            )
        }))
        .map_err(|_| {
            IndexedAlgebraError::Symbolica(
                "Symbolica panicked while normalizing a checked fixed-index specialization"
                    .to_owned(),
            )
        })?;
        Ok((
            self.wrap_checked_with_limits(raw, limits.exact_algebra)?,
            denominator_guard,
        ))
    }

    fn specialize_fixed_polynomial_authenticated(
        &self,
        value: &IndexedPolynomial,
        fixed: &[(usize, i64)],
        limits: IndexedAlgebraLimits,
    ) -> Result<IndexedPolynomial, IndexedAlgebraError> {
        let fixed = self.canonical_fixed_indices(fixed)?;
        let preflight = self.preflight_fixed_polynomial(&value.raw, &fixed, limits)?;
        Ok(IndexedPolynomial {
            raw: self.execute_fixed_polynomial(&value.raw, &fixed, limits, preflight)?,
            context: self.seal(),
        })
    }

    fn canonical_fixed_indices(
        &self,
        fixed: &[(usize, i64)],
    ) -> Result<Vec<(usize, i64)>, IndexedAlgebraError> {
        let mut canonical = Vec::new();
        canonical.try_reserve_exact(fixed.len()).map_err(|_| {
            IndexedAlgebraError::AllocationFailure {
                resource: "fixed-index assignments",
                requested: fixed.len(),
            }
        })?;
        canonical.extend_from_slice(fixed);
        canonical.sort_unstable_by_key(|(position, _)| *position);
        for window in canonical.windows(2) {
            if window[0].0 == window[1].0 {
                return Err(IndexedAlgebraError::DuplicateFixedIndex {
                    position: window[0].0,
                });
            }
        }
        if let Some(&(position, _)) = canonical
            .iter()
            .find(|(position, _)| *position >= self.index_count())
        {
            return Err(IndexedAlgebraError::FixedIndexOutOfRange {
                position,
                index_count: self.index_count(),
            });
        }
        Ok(canonical)
    }

    fn preflight_fixed_polynomial(
        &self,
        source: &CoefficientPolynomial,
        fixed: &[(usize, i64)],
        limits: IndexedAlgebraLimits,
    ) -> Result<SpecializationPreflight, IndexedAlgebraError> {
        validate_polynomial_on_map(
            source,
            &self.variables,
            crate::algebra::CoefficientPolynomialPart::Numerator,
            limits.exact_algebra,
        )?;
        check_limit(
            "fixed-index specialization output terms",
            source.nterms(),
            limits.exact_algebra.max_polynomial_terms,
            limits.exact_algebra.diagnostics_enabled,
        )?;
        let operations = estimated_indexed_mul(
            "fixed-index specialization power operations",
            source.nterms(),
            fixed.len(),
            limits.diagnostics_enabled,
        )?;
        check_limit(
            "fixed-index specialization power operations",
            operations,
            limits.max_specialization_power_operations,
            limits.diagnostics_enabled,
        )?;
        let mut assignment = vec![1_i64; self.index_count()];
        for &(position, value) in fixed {
            assignment[position] = value;
        }
        let base_count = self.base.variables().len();
        let mut largest = 0usize;
        for (coefficient, exponents) in source.coefficients.iter().zip(source.exponents_iter()) {
            largest = largest.max(specialization_integer_bit_bound(
                coefficient,
                exponents,
                base_count,
                &assignment,
            )?);
        }
        largest = estimated_indexed_add(
            "fixed-index specialization integer bits",
            largest,
            ceil_log2(source.nterms()),
            limits.diagnostics_enabled || limits.exact_algebra.diagnostics_enabled,
        )?;
        check_limit(
            "fixed-index specialization integer bits",
            largest,
            limits.max_specialization_integer_bits,
            limits.diagnostics_enabled,
        )?;
        Ok(SpecializationPreflight {
            output_term_bound: source.nterms(),
            output_exponent_entry_bound: estimated_indexed_mul(
                "fixed-index specialization output exponent entries",
                source.nterms(),
                self.variables.len(),
                limits.diagnostics_enabled || limits.exact_algebra.diagnostics_enabled,
            )?,
            largest_output_integer_bit_bound: largest,
        })
    }

    fn execute_fixed_polynomial(
        &self,
        source: &CoefficientPolynomial,
        fixed: &[(usize, i64)],
        limits: IndexedAlgebraLimits,
        preflight: SpecializationPreflight,
    ) -> Result<CoefficientPolynomial, IndexedAlgebraError> {
        let base_count = self.base.variables().len();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // Equal value on a thread-owned context: `source` belongs to the
            // shared owner program (`algebra::thread_owned`).
            let mut result = crate::algebra::thread_owned::clone_thread_owned(source);
            for (position, value) in fixed_index_execution_order(fixed) {
                let variable = base_count + position;
                if result.degree(variable) != 0 {
                    // Symbolica selects its last-active-variable fast path when
                    // possible; an unfixed higher variable must still be kept.
                    result = result.replace(variable, &Integer::from(value));
                }
            }
            result
        }))
        .map_err(|_| {
            IndexedAlgebraError::Symbolica(
                "Symbolica panicked during a checked fixed-index polynomial substitution"
                    .to_owned(),
            )
        })?;
        verify_polynomial_execution_envelope(
            &result,
            preflight.output_term_bound,
            preflight.output_exponent_entry_bound,
            preflight.largest_output_integer_bit_bound,
            "fixed-index specialization",
        )?;
        validate_polynomial_on_map(
            &result,
            &self.variables,
            crate::algebra::CoefficientPolynomialPart::Numerator,
            limits.exact_algebra,
        )?;
        Ok(result)
    }
}

pub(super) fn fixed_index_execution_order(
    canonical: &[(usize, i64)],
) -> impl Iterator<Item = (usize, i64)> + '_ {
    // The preflight discards terms annihilated by any zero assignment. Remove
    // those terms before evaluating nonzero powers, or an intermediate could
    // exceed its prospective integer-bit bound. Remaining independent constants
    // commute; descending positions favor Symbolica's native replace_last path.
    canonical
        .iter()
        .rev()
        .copied()
        .filter(|(_, value)| *value == 0)
        .chain(
            canonical
                .iter()
                .rev()
                .copied()
                .filter(|(_, value)| *value != 0),
        )
}

fn check_coefficient_specialization_normalization_limits(
    numerator_source: &CoefficientPolynomial,
    denominator_source: &CoefficientPolynomial,
    numerator: SpecializationPreflight,
    denominator: SpecializationPreflight,
    numerator_is_zero: bool,
    denominator_is_one: bool,
    variable_count: usize,
    limits: IndexedAlgebraLimits,
) -> Result<(), IndexedAlgebraError> {
    let normalization_input_term_pairs = estimated_indexed_mul(
        "coefficient specialization normalization input term pairs",
        numerator.output_term_bound.max(1),
        denominator.output_term_bound,
        limits.diagnostics_enabled || limits.exact_algebra.diagnostics_enabled,
    )?;
    check_limit(
        "coefficient specialization normalization input term pairs",
        normalization_input_term_pairs,
        limits.exact_algebra.max_term_operations,
        limits.exact_algebra.diagnostics_enabled,
    )?;

    let (numerator_bits, denominator_bits) = if numerator_is_zero || denominator_is_one {
        (
            numerator.largest_output_integer_bit_bound,
            denominator.largest_output_integer_bit_bound,
        )
    } else {
        let term_cap = limits.exact_algebra.max_polynomial_terms;
        (
            normalized_factor_envelope_from_source(
                numerator_source,
                0,
                variable_count,
                numerator.output_term_bound,
                numerator.largest_output_integer_bit_bound,
                term_cap,
                "coefficient specialization normalized numerator support",
                limits.diagnostics_enabled,
            )?
            .1,
            normalized_factor_envelope_from_source(
                denominator_source,
                0,
                variable_count,
                denominator.output_term_bound,
                denominator.largest_output_integer_bit_bound,
                term_cap,
                "coefficient specialization normalized denominator support",
                limits.diagnostics_enabled,
            )?
            .1,
        )
    };
    check_limit(
        "coefficient specialization normalized integer bits",
        numerator_bits.max(denominator_bits),
        limits.max_specialization_integer_bits,
        limits.diagnostics_enabled,
    )
}

fn normalized_factor_envelope_from_source(
    source: &CoefficientPolynomial,
    first_variable: usize,
    variable_count: usize,
    mapped_term_bound: usize,
    mapped_integer_bit_bound: usize,
    successful_term_cap: usize,
    resource: &'static str,
    diagnostics_enabled: bool,
) -> Result<(usize, usize), IndexedAlgebraError> {
    if source.is_zero() {
        return Ok((0, 0));
    }
    // A mixed-radix Kronecker image with radices degree_i+1 is injective on
    // every possible factor. Its degree is support_size-1. The univariate
    // Landau-Mignotte factor-height bound then gives
    //   bits(factor) <= bits(input) + degree + ceil(log2(input terms)).
    // This is intentionally coarse, but it remains finite, allocation-free,
    // and sound even when exact GCD division turns a sparse input into a dense
    // quotient such as (x^n-1)/(x-1).
    let mut support_size = 1usize;
    let variable_end = first_variable
        .checked_add(variable_count)
        .ok_or(IndexedAlgebraError::ResourceCountOverflow { resource })?;
    if variable_end > source.variables().len() {
        return Err(IndexedAlgebraError::WrongContext);
    }
    for variable in first_variable..variable_end {
        let mut degree = 0usize;
        for exponents in source.exponents_iter() {
            degree = degree.max(usize::from(exponents[variable]));
        }
        support_size =
            estimated_indexed_mul(resource, support_size, degree + 1, diagnostics_enabled)?;
    }
    // Exact division may materialize every monomial in this support before
    // the post-normalization authenticator sees the result. Reject the dense
    // support prospectively; `min(successful_term_cap)` would only turn the
    // configured term cap into a post-allocation publication gate.
    check_limit(
        resource,
        support_size,
        successful_term_cap,
        diagnostics_enabled,
    )?;
    let term_bound = support_size;
    let integer_bit_bound = estimated_indexed_add(
        resource,
        mapped_integer_bit_bound.max(1),
        estimated_indexed_add(
            resource,
            support_size.saturating_sub(1),
            ceil_log2(mapped_term_bound),
            diagnostics_enabled,
        )?,
        diagnostics_enabled,
    )?;
    Ok((term_bound, integer_bit_bound))
}

/// The product of `assignment[p]^exponent[p]` over the index positions of one term, as `i128` when every power
/// and the product fit (exact, checked arithmetic); `None` when they do not (the caller then multiplies exactly).
fn small_index_power_product(
    exponents: &[u16],
    base_count: usize,
    assignment: &[i64],
) -> Option<i128> {
    let mut product: i128 = 1;
    for (position, &value) in assignment.iter().enumerate() {
        let exponent = exponents[base_count + position];
        if exponent == 0 {
            continue;
        }
        let power = i128::from(value).checked_pow(u32::from(exponent))?;
        product = product.checked_mul(power)?;
    }
    Some(product)
}

/// What [`specialization_integer_bit_bound`] needs of one assigned index value.
#[derive(Clone, Copy)]
enum IndexValueBits {
    Zero,
    Unit,
    Bits(u64),
}

impl IndexValueBits {
    fn of(value: i64) -> Self {
        match value.unsigned_abs() {
            0 => Self::Zero,
            1 => Self::Unit,
            magnitude => Self::Bits(u64::from(u64::BITS - magnitude.leading_zeros())),
        }
    }
}

/// [`specialization_integer_bit_bound`] with the index value bit lengths computed once per call (same result).
fn specialization_integer_bit_bound_with(
    coefficient: &Integer,
    exponents: &[u16],
    base_count: usize,
    value_bits: &[IndexValueBits],
) -> Result<usize, IndexedAlgebraError> {
    let mut requested = integer_magnitude_bits(coefficient);
    if requested == 0 {
        return Ok(0);
    }
    for (position, bits) in value_bits.iter().enumerate() {
        let exponent = exponents[base_count + position];
        if exponent == 0 {
            continue;
        }
        match *bits {
            IndexValueBits::Zero => return Ok(0),
            IndexValueBits::Unit => {}
            IndexValueBits::Bits(value_bits) => {
                let power_bits = value_bits.checked_mul(u64::from(exponent)).ok_or(
                    IndexedAlgebraError::ResourceCountOverflow {
                        resource: "coefficient specialization integer bits",
                    },
                )?;
                requested = requested.checked_add(power_bits).ok_or(
                    IndexedAlgebraError::ResourceCountOverflow {
                        resource: "coefficient specialization integer bits",
                    },
                )?;
            }
        }
    }
    usize::try_from(requested).map_err(|_| IndexedAlgebraError::ResourceCountOverflow {
        resource: "coefficient specialization integer bits",
    })
}

fn specialization_integer_bit_bound(
    coefficient: &Integer,
    exponents: &[u16],
    base_count: usize,
    assignment: &[i64],
) -> Result<usize, IndexedAlgebraError> {
    let mut requested = integer_magnitude_bits(coefficient);
    if requested == 0 {
        return Ok(0);
    }
    for (position, value) in assignment.iter().copied().enumerate() {
        let exponent = exponents[base_count + position];
        if exponent == 0 {
            continue;
        }
        let magnitude = value.unsigned_abs();
        if magnitude == 0 {
            return Ok(0);
        }
        // Multiplication by (+/-1)^e does not grow the coefficient.  For all
        // other bases, e*bit_length(base) is a conservative bit bound for the
        // power and hence for its contribution to the product.
        if magnitude != 1 {
            let value_bits = u64::from(u64::BITS - magnitude.leading_zeros());
            let power_bits = value_bits.checked_mul(u64::from(exponent)).ok_or(
                IndexedAlgebraError::ResourceCountOverflow {
                    resource: "coefficient specialization integer bits",
                },
            )?;
            requested = requested.checked_add(power_bits).ok_or(
                IndexedAlgebraError::ResourceCountOverflow {
                    resource: "coefficient specialization integer bits",
                },
            )?;
        }
    }
    usize::try_from(requested).map_err(|_| IndexedAlgebraError::ResourceCountOverflow {
        resource: "coefficient specialization integer bits",
    })
}

#[cfg(test)]
mod engine_specialize_tests {
    use super::*;

    /// The i128 product and the per-call bit table give exactly the previous per-index results.
    #[test]
    fn small_products_and_bit_bounds_equal_the_previous_loops() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |m: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % m
        };
        let values = [
            0_i64,
            1,
            -1,
            2,
            -3,
            7,
            40,
            -1_000,
            1 << 20,
            -(1 << 40),
            i64::MAX,
            i64::MIN,
        ];
        let base_count = 2;
        for _ in 0..20_000 {
            let indices = 1 + next(20) as usize;
            let exponents: Vec<u16> = (0..base_count + indices).map(|_| next(6) as u16).collect();
            let assignment: Vec<i64> = (0..indices)
                .map(|_| values[next(values.len() as u64) as usize])
                .collect();
            let mut exact = Integer::one();
            for (position, &value) in assignment.iter().enumerate() {
                let exponent = exponents[base_count + position];
                if exponent != 0 {
                    exact *= Integer::from(value).pow(u64::from(exponent));
                }
            }
            if let Some(product) = small_index_power_product(&exponents, base_count, &assignment) {
                assert_eq!(
                    Integer::from(product),
                    exact,
                    "{exponents:?} {assignment:?}"
                );
            }
            let coefficient =
                Integer::from(values[next(values.len() as u64) as usize]) * Integer::from(3_i64);
            let bits: Vec<IndexValueBits> =
                assignment.iter().copied().map(IndexValueBits::of).collect();
            assert_eq!(
                specialization_integer_bit_bound_with(&coefficient, &exponents, base_count, &bits)
                    .ok(),
                specialization_integer_bit_bound(&coefficient, &exponents, base_count, &assignment)
                    .ok()
            );
        }
    }
}
