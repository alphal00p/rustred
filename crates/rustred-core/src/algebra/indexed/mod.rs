//! Authenticated exact coefficient fields with appended integral indices.
//!
//! A family is defined over a base field `K = Q(theta)`. Indexed identity
//! coefficients live in the strictly extended field `K(n)`, whose index
//! variables are internal RustRed symbols appended after every base variable.
//! Symbolica can automatically unify variable maps; this module deliberately
//! rejects that behavior at the authenticated boundary.

mod base_coefficients;
pub(crate) mod compact;
mod context;
mod error;
mod guard_preflight;
mod limits;
mod scope;
mod specialization;
mod translation;
mod value;

pub(crate) use base_coefficients::BaseCoefficientSystem;
pub use base_coefficients::IndexedGuardLimits;
pub(crate) use base_coefficients::IntegerZeroLocusDomainResolution;
#[cfg(test)]
pub(crate) use base_coefficients::IntegerZeroSetResolution;
pub use context::IndexedCoefficientContext;
pub use error::IndexedAlgebraError;
pub(crate) use guard_preflight::is_native_guard_preflight_refusal;
pub use limits::{IndexedAlgebraLimits, IndexedContextLimits};
pub(crate) use limits::{ceil_log2, integer_magnitude_bits};
pub(crate) use specialization::CompactDenominatorMemo;
pub use value::{IndexedCoefficient, IndexedPolynomial};

#[cfg(test)]
mod tests;
