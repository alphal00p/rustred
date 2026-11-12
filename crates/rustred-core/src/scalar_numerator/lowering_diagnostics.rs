//! Private opt-in dependent-test gate. No process-global conversion policy.
use super::WeightedScalarNumeratorLowering;
pub use super::weighted::polynomial::rejection::{
    DenominatorCounts, DenominatorRelation, OpaqueRejection, RejectionReason, RejectionStage,
    ShapeCounts,
};
use super::weighted::polynomial::testing;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
    pub rational: usize,
    pub generic: usize,
    /// Exact grouped rebuilds of the generic polynomial.
    pub grouped: usize,
    /// Canonical Q(i)(spectator) coefficient arithmetic.
    pub exact: usize,
}

pub fn current() -> Option<Counts> {
    testing::current().map(|(rational, generic, grouped, exact)| Counts {
        rational,
        generic,
        grouped,
        exact,
    })
}

/// Snapshot all lanes without changing the existing Counts structure.
pub fn current_with_opaque() -> Option<(Counts, usize)> {
    current().map(|counts| (counts, testing::opaque_calls()))
}

/// Synchronous scoped policy; never propagates implicitly to another thread.
/// Dependent tests must check `current()` before/after every observed lowering.
pub fn scoped<T>(force_generic: bool, run: impl FnOnce() -> T) -> (T, Counts) {
    let (value, rational, generic, grouped, exact) = testing::observed(force_generic, run);
    (
        value,
        Counts {
            rational,
            generic,
            grouped,
            exact,
        },
    )
}

/// Observe the additional formal-function lane without changing Counts or
/// the original scoped API. Read the extra counter before the scope restores it.
pub fn scoped_with_opaque<T>(force_generic: bool, run: impl FnOnce() -> T) -> (T, Counts, usize) {
    let ((value, opaque), counts) = scoped(force_generic, || {
        let value = run();
        (value, testing::opaque_calls())
    });
    (value, counts, opaque)
}

/// First opaque refusal in this scope; no diagnostic escapes its thread/lifetime.
pub fn first_opaque_rejection() -> Option<OpaqueRejection> {
    testing::current()?;
    super::weighted::polynomial::rejection::first()
}

/// Extend the existing scoped observation without changing earlier count APIs.
pub fn scoped_with_opaque_rejection<T>(
    force_generic: bool,
    run: impl FnOnce() -> T,
) -> (T, Counts, usize, Option<OpaqueRejection>) {
    let ((value, rejection), counts, opaque) = scoped_with_opaque(force_generic, || {
        let value = run();
        (value, first_opaque_rejection())
    });
    (value, counts, opaque, rejection)
}

/// Reuse the existing native cache charge for exact polynomial coefficients.
/// Atom payload/container sizes are charged separately by the dependent test;
/// neither accounting measure claims to equal process RSS.
pub fn coefficient_payload_bytes(value: &WeightedScalarNumeratorLowering) -> Result<usize, String> {
    crate::reduction::coefficient_cache_weight(value.terms().iter().map(|term| term.coefficient()))
        .map(|weight| weight.coefficient_bytes)
        .map_err(|error| error.to_string())
}
