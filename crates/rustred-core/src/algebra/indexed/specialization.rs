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
use super::compact::{CompactIndexedPolynomial, CompactPoly, ESCAPE};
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
        self.normalize_specialized_parts(numerator, denominator, limits)
    }

    /// The coefficient of a specialised numerator and denominator: the zero
    /// check, the nonconstant denominator kept as the nonzero guard, the
    /// normalisation and its validation (shared by the raw and the compact
    /// evaluation).
    fn normalize_specialized_parts(
        &self,
        numerator: CoefficientPolynomial,
        denominator: CoefficientPolynomial,
        limits: IndexedAlgebraLimits,
    ) -> Result<(Coefficient, Option<CoefficientPolynomial>), IndexedAlgebraError> {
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
                            specialized *= Integer::from(value).pow(u64::from(exponent));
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

#[allow(clippy::too_many_arguments)]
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

#[allow(clippy::too_many_arguments)]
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

// ----- walk1: the evaluation over CompactPoly (memlow1's stored form) -----
//
// The same checks, the same arithmetic and the same output as the raw path
// (`specialize_raw_parts`), read from the compact form: per call the bit
// bound and the i128 index product of each DISTINCT index part (slot) once,
// then one scan over (base exponent, slot, coefficient) appending with the
// same `append_monomial` in the same (Symbolica's) order. Refusals are the
// raw path's: the same limits checked in the same order with the same values.

/// walk1: a step's memo of specialised denominators. Valid for ONE assignment
/// (one key): the caller clears it before the next key. Keyed by the address
/// of the interned compact denominator, which the rule body keeps alive.
#[derive(Default)]
pub(crate) struct CompactDenominatorMemo {
    entries: std::collections::HashMap<usize, (SpecializationPreflight, CoefficientPolynomial)>,
    hits: u64,
}

#[allow(dead_code)]
impl CompactDenominatorMemo {
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(crate) fn hits(&self) -> u64 {
        self.hits
    }
}

/// The bit bound of one slot at one assignment (see `compact_slot_bits`).
#[derive(Clone, Copy)]
enum SlotBits {
    /// An index of the part is assigned 0: every term of the slot bounds to 0.
    Zero,
    /// The summed `bits(value) x exponent` of the part (at most `u64::MAX / 2`).
    Bits(u64),
    /// Too large for the shortcut: each term runs the raw path's checked loop.
    Exact,
}

impl IndexedCoefficientContext {
    /// walk1: [`Self::specialize_sealed_parts`] read from the compact forms of
    /// the numerator and the denominator (same context check, same limits in
    /// the same order, same arithmetic, same result). `memo` (one assignment)
    /// reuses the specialised denominator of an interned compact denominator.
    /// compact-poly-land: the parts are held only compact; the evaluation
    /// reads their context and the compact monomials (a context with more
    /// than one base variable rebuilds them for the raw path).
    pub(crate) fn specialize_sealed_compact(
        &self,
        numerator: &CompactIndexedPolynomial,
        denominator: &CompactIndexedPolynomial,
        assignment: &[i64],
        limits: IndexedAlgebraLimits,
        memo: Option<&mut CompactDenominatorMemo>,
    ) -> Result<(Coefficient, Option<CoefficientPolynomial>), IndexedAlgebraError> {
        if !self.owns_fingerprint(&numerator.shape().context) || !self.owns_fingerprint(&denominator.shape().context) {
            return Err(IndexedAlgebraError::WrongContext);
        }
        self.validate_index_arity(assignment)?;
        let assignment = &assignment[..self.index_count()];
        if self.base.variables().len() != 1 {
            // the compact evaluation serves one base variable (memlow1's compile)
            let (numerator, denominator) = (numerator.rebuild(), denominator.rebuild());
            return self.specialize_raw_parts(&numerator.raw, &denominator.raw, assignment, limits);
        }
        let value_bits: Vec<IndexValueBits> = assignment.iter().copied().map(IndexValueBits::of).collect();
        let (num, den) = (numerator.compact(), denominator.compact());
        let numerator_preflight = self.preflight_specialize_compact(num, &value_bits, limits)?;
        let key = std::ptr::from_ref(den) as usize;
        let memoized = memo.as_ref().and_then(|memo| memo.entries.get(&key).cloned());
        let denominator_preflight = match &memoized {
            Some((preflight, _)) => *preflight,
            None => self.preflight_specialize_compact(den, &value_bits, limits)?,
        };
        check_compact_normalization_limits(num, den, numerator_preflight, denominator_preflight, limits)?;
        let numerator_value = self.execute_specialize_compact(num, assignment, limits, numerator_preflight)?;
        let denominator_value = match memoized {
            Some((_, value)) => {
                if let Some(memo) = memo {
                    memo.hits += 1;
                }
                value
            }
            None => {
                let value = self.execute_specialize_compact(den, assignment, limits, denominator_preflight)?;
                if let Some(memo) = memo {
                    memo.entries.insert(key, (denominator_preflight, value.clone()));
                }
                value
            }
        };
        self.normalize_specialized_parts(numerator_value, denominator_value, limits)
    }

    /// [`Self::preflight_specialize_polynomial_raw`] of the polynomial `source`
    /// was compiled from (same checks, order and values).
    fn preflight_specialize_compact(
        &self,
        source: &CompactPoly,
        value_bits: &[IndexValueBits],
        limits: IndexedAlgebraLimits,
    ) -> Result<SpecializationPreflight, IndexedAlgebraError> {
        let nterms = source.nterms();
        check_limit(
            "coefficient specialization output terms",
            nterms,
            limits.exact_algebra.max_polynomial_terms,
            limits.exact_algebra.diagnostics_enabled,
        )?;
        let operations = estimated_indexed_mul(
            "coefficient specialization power operations",
            nterms,
            self.index_count(),
            limits.diagnostics_enabled,
        )?;
        check_limit(
            "coefficient specialization power operations",
            operations,
            limits.max_specialization_power_operations,
            limits.diagnostics_enabled,
        )?;
        let slot_bits = compact_slot_bits(source, value_bits);
        let mut largest_term_bits = 0usize;
        let mut escapes = source.escapes.iter();
        for j in 0..nterms {
            let slot = source.slots[j];
            let requested = if source.coefficients[j] == ESCAPE {
                let (_, escaped) = escapes.next().expect("an escape per ESCAPE marker");
                compact_term_bits(escaped, source.part(slot), slot_bits[slot as usize], value_bits)?
            } else {
                compact_term_bits(
                    &Integer::Single(source.coefficients[j]),
                    source.part(slot),
                    slot_bits[slot as usize],
                    value_bits,
                )?
            };
            check_limit(
                "coefficient specialization integer bits",
                requested,
                limits.max_specialization_integer_bits,
                limits.diagnostics_enabled,
            )?;
            largest_term_bits = largest_term_bits.max(requested);
        }
        let collision_bits = ceil_log2(nterms);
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
            nterms,
            1,
            limits.diagnostics_enabled || limits.exact_algebra.diagnostics_enabled,
        )?;
        Ok(SpecializationPreflight {
            output_term_bound: nterms,
            output_exponent_entry_bound,
            largest_output_integer_bit_bound: collected_bits,
        })
    }

    /// [`Self::execute_specialize_polynomial_raw`] of the polynomial `source`
    /// was compiled from: one scan, the slot's i128 index product, the same
    /// `append_monomial` in the same order, the same output checks.
    fn execute_specialize_compact(
        &self,
        source: &CompactPoly,
        assignment: &[i64],
        limits: IndexedAlgebraLimits,
        preflight: SpecializationPreflight,
    ) -> Result<CoefficientPolynomial, IndexedAlgebraError> {
        let mut result = crate::algebra::thread_owned::zero_with_capacity_thread_owned(
            &self.base.template().numerator,
            source.nterms(),
        );
        let products = compact_slot_products(source, assignment);
        let mut escapes = source.escapes.iter();
        for j in 0..source.nterms() {
            let slot = source.slots[j];
            let product = products[slot as usize];
            let coefficient = source.coefficients[j];
            let specialized = if coefficient == ESCAPE {
                let (_, escaped) = escapes.next().expect("an escape per ESCAPE marker");
                specialize_compact_term(escaped.clone(), product, source.part(slot), assignment)
            } else {
                match product {
                    Some(1) => Integer::Single(coefficient),
                    // the same value and variant as `Single(c) * Integer::from(p)` (Symbolica normalises both)
                    Some(p) => match i128::from(coefficient).checked_mul(p) {
                        Some(value) => Integer::from(value),
                        None => Integer::Single(coefficient) * Integer::from(p),
                    },
                    None => specialize_compact_term(Integer::Single(coefficient), None, source.part(slot), assignment),
                }
            };
            result.append_monomial(specialized, &[u16::from(source.base_exponents[j])]);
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

/// The bit bound of each slot at one assignment: [`SlotBits::Bits`] when the
/// raw path's checked loop cannot overflow on that part, [`SlotBits::Zero`]
/// when it meets a zero-valued index before any possible overflow.
fn compact_slot_bits(source: &CompactPoly, value_bits: &[IndexValueBits]) -> Vec<SlotBits> {
    let slots = source.offsets.len().saturating_sub(1);
    (0..slots as u32)
        .map(|slot| {
            let mut sum = 0u64;
            for &(position, exponent) in source.part(slot) {
                match value_bits[usize::from(position)] {
                    IndexValueBits::Zero => return SlotBits::Zero,
                    IndexValueBits::Unit => {}
                    IndexValueBits::Bits(bits) => match bits.checked_mul(u64::from(exponent)) {
                        Some(power) if sum.saturating_add(power) <= u64::MAX / 2 => sum += power,
                        _ => return SlotBits::Exact,
                    },
                }
            }
            SlotBits::Bits(sum)
        })
        .collect()
}

/// [`specialization_integer_bit_bound_with`] of one term from its slot.
fn compact_term_bits(
    coefficient: &Integer,
    part: &[(u8, u8)],
    slot: SlotBits,
    value_bits: &[IndexValueBits],
) -> Result<usize, IndexedAlgebraError> {
    let overflow = IndexedAlgebraError::ResourceCountOverflow {
        resource: "coefficient specialization integer bits",
    };
    let mut requested = integer_magnitude_bits(coefficient);
    if requested == 0 {
        return Ok(0);
    }
    match slot {
        SlotBits::Zero => return Ok(0),
        // both below 2^63: no overflow, as in the raw loop
        SlotBits::Bits(bits) => requested += bits,
        SlotBits::Exact => {
            for &(position, exponent) in part {
                match value_bits[usize::from(position)] {
                    IndexValueBits::Zero => return Ok(0),
                    IndexValueBits::Unit => {}
                    IndexValueBits::Bits(bits) => {
                        let power = bits.checked_mul(u64::from(exponent)).ok_or(overflow.clone())?;
                        requested = requested.checked_add(power).ok_or(overflow.clone())?;
                    }
                }
            }
        }
    }
    usize::try_from(requested).map_err(|_| overflow)
}

/// [`small_index_power_product`] of each slot (the same checked operations in
/// the same order).
fn compact_slot_products(source: &CompactPoly, assignment: &[i64]) -> Vec<Option<i128>> {
    let slots = source.offsets.len().saturating_sub(1);
    (0..slots as u32)
        .map(|slot| {
            let mut product: i128 = 1;
            for &(position, exponent) in source.part(slot) {
                let power = i128::from(assignment[usize::from(position)]).checked_pow(u32::from(exponent))?;
                product = product.checked_mul(power)?;
            }
            Some(product)
        })
        .collect()
}

/// The raw path's term arithmetic for an escaped coefficient or a part whose
/// product leaves i128.
fn specialize_compact_term(
    coefficient: Integer,
    product: Option<i128>,
    part: &[(u8, u8)],
    assignment: &[i64],
) -> Integer {
    match product {
        Some(1) => coefficient,
        Some(product) => coefficient * Integer::from(product),
        None => {
            let mut specialized = coefficient;
            for &(position, exponent) in part {
                specialized *= Integer::from(assignment[usize::from(position)]).pow(u64::from(exponent));
            }
            specialized
        }
    }
}

/// [`check_coefficient_specialization_normalization_limits`] from the compact
/// forms (one base variable: its degree is the summary's).
fn check_compact_normalization_limits(
    numerator_source: &CompactPoly,
    denominator_source: &CompactPoly,
    numerator: SpecializationPreflight,
    denominator: SpecializationPreflight,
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
    let numerator_is_zero = numerator_source.nterms() == 0;
    let denominator_is_one = compact_is_one(denominator_source);
    let (numerator_bits, denominator_bits) = if numerator_is_zero || denominator_is_one {
        (
            numerator.largest_output_integer_bit_bound,
            denominator.largest_output_integer_bit_bound,
        )
    } else {
        let term_cap = limits.exact_algebra.max_polynomial_terms;
        (
            normalized_factor_envelope_compact(
                numerator_source,
                numerator.output_term_bound,
                numerator.largest_output_integer_bit_bound,
                term_cap,
                "coefficient specialization normalized numerator support",
                limits.diagnostics_enabled,
            )?
            .1,
            normalized_factor_envelope_compact(
                denominator_source,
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

/// [`normalized_factor_envelope_from_source`] over the one base variable.
fn normalized_factor_envelope_compact(
    source: &CompactPoly,
    mapped_term_bound: usize,
    mapped_integer_bit_bound: usize,
    successful_term_cap: usize,
    resource: &'static str,
    diagnostics_enabled: bool,
) -> Result<(usize, usize), IndexedAlgebraError> {
    if source.nterms() == 0 {
        return Ok((0, 0));
    }
    let degree = usize::from(source.summary.max_base_exponent);
    let support_size = estimated_indexed_mul(resource, 1, degree + 1, diagnostics_enabled)?;
    check_limit(resource, support_size, successful_term_cap, diagnostics_enabled)?;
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
    Ok((support_size, integer_bit_bound))
}

/// `is_one` of the polynomial a compact form was compiled from.
fn compact_is_one(source: &CompactPoly) -> bool {
    source.nterms() == 1
        && source.coefficients[0] == 1
        && source.base_exponents[0] == 0
        && source.part(source.slots[0]).is_empty()
}

#[cfg(test)]
mod compact_eval_tests {
    use super::*;
    use crate::algebra::CoefficientContext;
    use std::sync::Arc;

    /// A small deterministic generator (no test dependency).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn signed(&mut self, magnitude: i64) -> i64 {
            (self.below(2 * magnitude as u64 + 1) as i64) - magnitude
        }
    }

    fn context(indices: usize) -> IndexedCoefficientContext {
        let base = CoefficientContext::new(["d"]);
        IndexedCoefficientContext::try_new(&base, "compact-eval", indices).unwrap()
    }

    /// A random polynomial in d and the indices: small and escaped
    /// coefficients (i64::MIN, i128, beyond i128), sparse index parts shared
    /// between monomials, now and then an exponent that leaves i128.
    fn random_polynomial(c: &IndexedCoefficientContext, rng: &mut Rng, indices: usize) -> IndexedPolynomial {
        let template = c.zero().split_sealed().0;
        let mut p = template.raw.zero();
        let parts: Vec<Vec<u16>> = (0..1 + rng.below(6))
            .map(|_| {
                (0..indices)
                    .map(|_| match rng.below(10) {
                        0..=5 => 0,
                        6..=8 => 1 + rng.below(4) as u16,
                        _ => 1 + rng.below(40) as u16,
                    })
                    .collect()
            })
            .collect();
        for _ in 0..rng.below(40) {
            let part = &parts[rng.below(parts.len() as u64) as usize];
            let mut exponents = vec![rng.below(7) as u16];
            exponents.extend_from_slice(part);
            let value = match rng.below(20) {
                0 => Integer::Single(i64::MIN),
                1 => Integer::from(i128::from(i64::MAX) * i128::from(rng.signed(1 << 40))),
                2 => Integer::from(i128::MAX) * Integer::from(rng.signed(1000)),
                _ => Integer::Single(rng.signed(60)),
            };
            p.append_monomial(value, &exponents);
        }
        IndexedPolynomial {
            raw: p,
            context: Arc::clone(&template.context),
        }
    }

    /// compact-poly-land: the part held ONLY compact (no raw monomials).
    fn compiled(p: &IndexedPolynomial) -> CompactIndexedPolynomial {
        let compact = CompactIndexedPolynomial::compile(p).expect("compiles");
        assert_eq!(compact.shape().raw.nterms(), 0);
        compact
    }

    fn assignment(rng: &mut Rng, indices: usize) -> Vec<i64> {
        (0..indices)
            .map(|_| match rng.below(12) {
                0 => 0,
                1 => rng.signed(1_000_000_000_000),
                2 => i64::MIN + rng.below(3) as i64,
                _ => rng.signed(7),
            })
            .collect()
    }

    fn limit_sets() -> Vec<IndexedAlgebraLimits> {
        let default = IndexedAlgebraLimits::default();
        let mut tight_bits = default;
        tight_bits.max_specialization_integer_bits = 150;
        let mut tight_terms = default;
        tight_terms.exact_algebra.max_polynomial_terms = 12;
        let mut tight_operations = default;
        tight_operations.max_specialization_power_operations = 40;
        let mut tight_pairs = default;
        tight_pairs.exact_algebra.max_term_operations = 60;
        vec![default, tight_bits, tight_terms, tight_operations, tight_pairs]
    }

    /// The compact evaluation gives the raw path's result on random
    /// polynomials, keys and limits: the same coefficient, the same guard,
    /// the same refusal.
    #[test]
    fn the_compact_evaluation_is_the_raw_specialisation() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let (mut ok, mut refused) = (0, 0);
        for round in 0..400 {
            let indices = [1, 2, 3, 5, 8][round % 5];
            let c = context(indices);
            let numerator = random_polynomial(&c, &mut rng, indices);
            let mut denominator = random_polynomial(&c, &mut rng, indices);
            if round % 7 == 0 {
                denominator = c.zero().split_sealed().1; // the constant 1
            }
            let (cn, cd) = (compiled(&numerator), compiled(&denominator));
            for _ in 0..6 {
                let key = assignment(&mut rng, indices);
                for limits in limit_sets() {
                    let raw = c.specialize_sealed_parts(&numerator, &denominator, &key, limits);
                    let compact = c.specialize_sealed_compact(&cn, &cd, &key, limits, None);
                    assert_eq!(compact, raw, "round {round} key {key:?}");
                    if let (Ok((a, _)), Ok((b, _))) = (&compact, &raw) {
                        assert_eq!(a.numerator.coefficients, b.numerator.coefficients, "integer variants");
                        assert_eq!(a.denominator.coefficients, b.denominator.coefficients, "integer variants");
                    }
                    if raw.is_ok() { ok += 1 } else { refused += 1 }
                }
            }
        }
        assert!(ok > 1000 && refused > 100, "both outcomes covered: {ok} / {refused}");
    }

    /// With the memo the denominator of many terms at one key is specialised
    /// once; every result stays the raw one.
    #[test]
    fn the_denominator_memo_changes_no_result() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for round in 0..60 {
            let indices = [2, 3, 5][round % 3];
            let c = context(indices);
            let denominator = random_polynomial(&c, &mut rng, indices);
            let cd = compiled(&denominator);
            let numerators: Vec<_> = (0..8).map(|_| random_polynomial(&c, &mut rng, indices)).collect();
            let key = assignment(&mut rng, indices);
            let limits = IndexedAlgebraLimits::default();
            let mut memo = CompactDenominatorMemo::default();
            for numerator in &numerators {
                let cn = compiled(numerator);
                let raw = c.specialize_sealed_parts(numerator, &denominator, &key, limits);
                let compact = c.specialize_sealed_compact(&cn, &cd, &key, limits, Some(&mut memo));
                assert_eq!(compact, raw, "round {round}");
            }
            memo.clear();
        }
    }

    /// compact-poly-land (b, d): compact-only and raw evaluations agree on
    /// many-index polynomials of high degree (exponents up to 255, the
    /// compact form's bound) at keys with negative and large indices, with
    /// zero, constant and extreme (i64::MIN, i64::MAX, beyond i128)
    /// coefficients: the same coefficient, guard and refusal.
    #[test]
    fn compact_only_and_raw_agree_on_high_degrees_and_negative_indices() {
        let mut rng = Rng(0x6a09_e667_f3bc_c908);
        let indices = 8;
        let c = context(indices);
        let template = c.zero().split_sealed().0;
        let build = |terms: &[(Integer, [u16; 9])]| {
            let mut p = template.raw.zero();
            for (value, exponents) in terms {
                p.append_monomial(value.clone(), exponents);
            }
            IndexedPolynomial { raw: p, context: Arc::clone(&template.context) }
        };
        let huge = Integer::from(i128::MAX) * Integer::from(i128::MAX);
        let fixed = [
            build(&[]),
            build(&[(Integer::from(1), [0; 9])]),
            build(&[(Integer::from(i64::MIN), [0; 9])]),
            build(&[(Integer::from(i64::MAX), [255, 0, 0, 0, 0, 0, 0, 0, 0])]),
            build(&[(huge.clone(), [0, 255, 0, 0, 0, 0, 0, 0, 255]), (Integer::from(-3), [1, 0, 0, 0, 0, 0, 0, 0, 0])]),
            build(&[(Integer::from(2), [3, 1, 1, 1, 1, 1, 1, 1, 1]), (Integer::from(-1), [0, 2, 0, 9, 0, 0, 0, 0, 1])]),
        ];
        let high_degree = |rng: &mut Rng| {
            let mut terms: Vec<(Integer, [u16; 9])> = Vec::new();
            for _ in 0..1 + rng.below(24) {
                let mut exponents = [0_u16; 9];
                for e in exponents.iter_mut() {
                    *e = match rng.below(8) {
                        0..=4 => 0,
                        5 => 1 + rng.below(3) as u16,
                        6 => 200 + rng.below(56) as u16,
                        _ => 255,
                    };
                }
                let value = match rng.below(6) {
                    0 => Integer::from(i64::MIN),
                    1 => Integer::from(i64::MAX),
                    2 => huge.clone() * Integer::from(rng.signed(9) | 1),
                    _ => Integer::from(rng.signed(100) | 1),
                };
                terms.push((value, exponents));
            }
            build(&terms)
        };
        let negative = |rng: &mut Rng| -> Vec<i64> {
            (0..indices)
                .map(|_| match rng.below(6) {
                    0 => 0,
                    1 => -1,
                    2 => -(1 + rng.below(9) as i64),
                    3 => -(1 << 40) - rng.below(1000) as i64,
                    4 => i64::MIN + rng.below(2) as i64,
                    _ => rng.signed(5),
                })
                .collect()
        };
        let (mut ok, mut refused) = (0, 0);
        for round in 0..120 {
            let numerator = if round < fixed.len() { fixed[round].clone() } else { high_degree(&mut rng) };
            let denominator = match round % 3 {
                0 => c.zero().split_sealed().1,
                1 => fixed[round % fixed.len()].clone(),
                _ => high_degree(&mut rng),
            };
            if denominator.raw.is_zero() {
                continue;
            }
            let (cn, cd) = (compiled(&numerator), compiled(&denominator));
            assert_eq!(cn.rebuild(), numerator);
            for _ in 0..4 {
                let key = negative(&mut rng);
                for limits in limit_sets() {
                    let raw = c.specialize_sealed_parts(&numerator, &denominator, &key, limits);
                    let compact = c.specialize_sealed_compact(&cn, &cd, &key, limits, None);
                    assert_eq!(compact, raw, "round {round} key {key:?}");
                    if let (Ok((a, _)), Ok((b, _))) = (&compact, &raw) {
                        assert_eq!(a.numerator.coefficients, b.numerator.coefficients, "integer variants");
                        assert_eq!(a.denominator.coefficients, b.denominator.coefficients, "integer variants");
                    }
                    if raw.is_ok() { ok += 1 } else { refused += 1 }
                }
            }
        }
        assert!(ok > 100 && refused > 20, "both outcomes covered: {ok} / {refused}");
    }

    /// compact-poly-land (d): a context with two base variables has no
    /// compact evaluation; its compact-only parts rebuild for the raw path
    /// and give its result.
    #[test]
    fn two_base_variables_rebuild_the_compact_parts() {
        let base = CoefficientContext::new(["d", "x"]);
        let c = IndexedCoefficientContext::try_new(&base, "compact-two-base", 2).unwrap();
        let (d, x) = (c.lift(&base.parameter("d").unwrap()).unwrap(), c.lift(&base.parameter("x").unwrap()).unwrap());
        let (n0, n1) = (c.index(0).unwrap(), c.index(1).unwrap());
        let mut numerator = c.integer(1);
        let factor = c.sub(&c.add(&x, &c.mul(&d, &n0).unwrap()).unwrap(), &c.integer(3)).unwrap();
        for _ in 0..3 {
            numerator = c.mul(&numerator, &factor).unwrap();
        }
        numerator = c.mul(&numerator, &c.add(&n1, &c.integer(2)).unwrap()).unwrap();
        let denominator = c.add(&c.mul(&x, &n1).unwrap(), &c.integer(5)).unwrap();
        let (numerator, _) = numerator.split_sealed();
        let (denominator, _) = denominator.split_sealed();
        let (cn, cd) = (compiled(&numerator), compiled(&denominator));
        for key in [[0, 0], [1, -1], [-3, 7], [-1_000_000, 2], [5, -5]] {
            let raw = c.specialize_sealed_parts(&numerator, &denominator, &key, IndexedAlgebraLimits::default());
            let compact = c.specialize_sealed_compact(&cn, &cd, &key, IndexedAlgebraLimits::default(), None);
            assert!(raw.is_ok(), "{key:?}");
            assert_eq!(compact, raw, "{key:?}");
        }
    }
}
