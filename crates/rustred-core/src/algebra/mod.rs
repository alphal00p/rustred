//! Exact Symbolica-backed scalar algebra used throughout RustRed.

mod coefficient;
pub mod indexed;
pub(crate) mod matrix;
pub mod reconstruct;
mod symbol;
pub(crate) mod thread_owned;

pub use coefficient::{
    Coefficient, CoefficientContext, CoefficientContextError, CoefficientPolynomial,
    CoefficientPolynomialPart, ExactAlgebraError, ExactAlgebraLimits, ExactAlgebraOperation,
    PlainText, SYMBOLICA_COEFFICIENT_EXPONENT_LIMIT,
};
pub(crate) use coefficient::{
    FactorizedCoefficient, coefficient_clone_owned_retained_byte_bound,
    integer_clone_owned_heap_byte_bound, polynomial_clone_owned_heap_byte_bound,
    validate_coefficient_on_map, validate_coefficient_structure_on_map, validate_polynomial_on_map,
};
pub(crate) use indexed::BaseCoefficientSystem;
pub(crate) use indexed::CompactDenominatorMemo;
pub use indexed::{
    IndexedAlgebraError, IndexedAlgebraLimits, IndexedCoefficient, IndexedCoefficientContext,
    IndexedContextLimits, IndexedGuardLimits, IndexedPolynomial,
};
pub(crate) use symbol::is_exact_plain_symbol;
