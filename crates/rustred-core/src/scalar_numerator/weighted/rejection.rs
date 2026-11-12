//! First opaque-collector refusal in the existing opt-in diagnostic scope.
//! No Atoms, symbol names, formatting, or unbounded event storage are retained.
use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectionReason {
    NumeratorSupport,
    DenominatorSupport,
    NumeratorDegree,
    DenominatorDegree,
    ArithmeticOverflow,
    NodeLimit,
    DepthLimit,
    VariableLimit,
    PowerExponentConversion,
    PowerLimit,
    HiddenCoordinateOrLoopMomentum,
    SymbolPolicy,
    NumericKind,
    NegativeCoordinatePower,
    DiagnosticLimits,
    PreparedCoordinateMap,
    ScalarConversion,
    CoefficientVariableMap,
    CoefficientSupport,
    PairWork,
    PolynomialSupport,
    OutputCoordinateMap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectionStage {
    Admission,
    ShapeAdd,
    ShapeMultiply,
    ShapePower,
    ScalarConversion,
    PolynomialMultiply,
    PolynomialAdd,
    Output,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenominatorRelation {
    Unknown,
    Equal,
    LeftDividesRight,
    RightDividesLeft,
    Overlap,
    Disjoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShapeCounts {
    pub numerator: usize,
    pub denominator: usize,
    pub numerator_degree: usize,
    pub denominator_degree: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DenominatorCounts {
    pub relation: DenominatorRelation,
    pub left_factors: usize,
    pub right_factors: usize,
    pub shared_factors: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpaqueRejection {
    pub reason: RejectionReason,
    pub stage: RejectionStage,
    /// For overflow no finite observed count exists, so both are absent.
    pub observed: Option<usize>,
    pub limit: Option<usize>,
    /// Resulting conservative bounds, before admission rejects them.
    pub shape: Option<ShapeCounts>,
    pub denominators: Option<DenominatorCounts>,
}

thread_local! {
    static FIRST: Cell<Option<OpaqueRejection>> = const { Cell::new(None) };
    static IN_OPAQUE_ATTEMPT: Cell<bool> = const { Cell::new(false) };
}

pub(in crate::scalar_numerator) fn first() -> Option<OpaqueRejection> {
    FIRST.with(Cell::get)
}

pub(super) fn recording() -> bool {
    IN_OPAQUE_ATTEMPT.with(Cell::get) && FIRST.with(|first| first.get().is_none())
}

pub(super) fn record(reason: RejectionReason, stage: RejectionStage) {
    record_counts(reason, stage, None, None, None);
}

pub(super) fn record_counts(
    reason: RejectionReason,
    stage: RejectionStage,
    observed: Option<usize>,
    limit: Option<usize>,
    shape: Option<ShapeCounts>,
) {
    if recording() {
        FIRST.with(|first| {
            first.set(Some(OpaqueRejection {
                reason,
                stage,
                observed,
                limit,
                shape,
                denominators: None,
            }));
        });
    }
}

/// Shares the lifetime and unwind behavior of testing::observed.
pub(super) struct Scope(Option<OpaqueRejection>, bool);
impl Scope {
    pub(super) fn new() -> Self {
        Self(
            FIRST.with(|first| first.replace(None)),
            IN_OPAQUE_ATTEMPT.with(|active| active.replace(false)),
        )
    }
}
impl Drop for Scope {
    fn drop(&mut self) {
        FIRST.with(|first| first.set(self.0));
        IN_OPAQUE_ATTEMPT.with(|active| active.set(self.1));
    }
}

/// Strict-lane misses must never mask the later opaque-lane refusal.
pub(super) struct Attempt(bool);
impl Attempt {
    pub(super) fn new() -> Self {
        let enabled = super::testing::current().is_some();
        Self(IN_OPAQUE_ATTEMPT.with(|active| active.replace(enabled)))
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        IN_OPAQUE_ATTEMPT.with(|active| active.set(self.0));
    }
}

/// Capture small structural counts only while diagnostics are requested.
/// The original arithmetic still determines both success and refusal.
pub(super) struct ShapeObservation {
    stage: RejectionStage,
    enabled: bool,
    denominators: Option<DenominatorCounts>,
}
impl ShapeObservation {
    pub(super) fn new(
        stage: RejectionStage,
        denominators: impl FnOnce() -> Option<DenominatorCounts>,
    ) -> Self {
        let enabled = recording();
        Self {
            stage,
            enabled,
            denominators: enabled.then(denominators).flatten(),
        }
    }
    pub(super) fn finish(self, refused: bool) {
        if !self.enabled || !refused {
            return;
        }
        // A failed checked_* operation precedes admissible(), so it has no
        // finite bound to report. An explicit bound/power refusal wins.
        record(RejectionReason::ArithmeticOverflow, self.stage);
        FIRST.with(|first| {
            if let Some(mut rejection) = first.get() {
                rejection.stage = self.stage;
                rejection.denominators = self.denominators;
                first.set(Some(rejection));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_rejection_scope_keeps_first_and_restores_on_unwind() {
        assert!(super::super::testing::current().is_none());
        let (_, _, _, _, _) = super::super::testing::observed(false, || {
            // Strict or inactive attempts are intentionally invisible.
            record(RejectionReason::SymbolPolicy, RejectionStage::Admission);
            assert!(first().is_none());
            {
                let _attempt = Attempt::new();
                record(
                    RejectionReason::PowerExponentConversion,
                    RejectionStage::Admission,
                );
                record(
                    RejectionReason::ScalarConversion,
                    RejectionStage::ScalarConversion,
                );
            }
            assert_eq!(
                first().unwrap().reason,
                RejectionReason::PowerExponentConversion
            );
            let nested = std::panic::catch_unwind(|| {
                super::super::testing::observed(false, || ());
            });
            assert!(nested.is_err());
            assert_eq!(
                first().unwrap().reason,
                RejectionReason::PowerExponentConversion
            );
        });
        assert!(first().is_none());
        let panic = std::panic::catch_unwind(|| {
            super::super::testing::observed(false, || {
                let _attempt = Attempt::new();
                record(RejectionReason::VariableLimit, RejectionStage::Admission);
                panic!("exercise diagnostic unwind");
            });
        });
        assert!(panic.is_err());
        assert!(first().is_none());
        assert!(super::super::testing::current().is_none());
        super::super::testing::observed(false, || assert!(first().is_none()));
    }
}
