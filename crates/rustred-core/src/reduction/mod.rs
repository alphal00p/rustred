//! Deterministic application of sealed closing artifacts.
//!
//! [`Reducer`] is independent of loop count and topology: it consumes ordered
//! guarded rules and explicit terminals from a sealed
//! [`crate::foundry::artifact::ClosedArtifact`]. Installed unit-mass `K = 1`
//! and `K = 3` artifacts exercise ordinary rules, guarded exceptional cells,
//! exact symmetry routing, and immutable lower-family factorization.

pub(crate) mod cache_policy;
pub(crate) mod depth_first_without_memoization;
mod error;
pub(crate) mod guard_union;
pub(crate) mod guarded_cache;
pub(crate) mod guarded_capture;
mod model;
pub(crate) mod ordered_reduction;
#[cfg(test)]
pub(crate) use ordered_reduction::light_capture;
#[cfg(test)]
pub(crate) use ordered_reduction::test_set_journal;
mod reducer;
mod strategy;
pub mod terminal_normalization;
pub mod terminal_relations;

pub use cache_policy::CompletedCachePolicy;
pub use error::ReductionError;
pub(crate) use error::resource_limit_error;
pub use guarded_cache::{
    ClosedUnitMassProgram, GuardedCacheBacking, GuardedCacheBackingError,
    GuardedCacheBackingErrorKind, GuardedCacheError, GuardedRootCache, GuardedRootCacheStatistics,
    GuardedRootExportError, GuardedRootExportStatistics, GuardedRootResult, GuardedRootSource,
};
pub use guarded_capture::{GuardedCaptureStatistics, GuardedIntermediateCapture};
pub use model::{
    HomogeneousMasterCoefficient, HomogeneousMasterDecomposition, MasterDecomposition,
    ReductionLimits, ReductionStatistics,
};
pub(crate) use ordered_reduction::coefficient_valuation;
pub use ordered_reduction::inspection::{
    OrderedFrontierEntry, OrderedKeyStage, OrderedPhaseBoundary, OrderedPhaseDescriptor,
    OrderedPhaseEvent, OrderedPhaseInspector,
};
pub use ordered_reduction::step_cache::{
    ORDERED_STEP_CACHE_SCHEMA, ORDERED_STEP_SEMANTICS, OrderedStepCache, OrderedStepCacheAdapter,
    OrderedStepCacheBinding, OrderedStepCacheOptions, OrderedStepCacheSaveReport,
    OrderedStepCacheShardStatistics, OrderedStepCacheStatistics, OrderedStepShard,
    OrderedStepShardState, OrderedStepStage,
};
pub use ordered_reduction::{
    ComposedTerminals, ModularCommon, ORDERED_TAIL_SCHEMA, ORDERED_TAIL_SEMANTICS,
    OrderedCompositionPlan, OrderedCompositionStage, OrderedProfile, OrderedSchedulerOptions,
    OrderedTailTable, OrderedTailTableStatistics, OrderedTerminalComposer,
    OrderedTerminalComposerSlot, OrderedWeightArithmetic, ParseOrderedWeightArithmeticError,
    PolynomialDenominators, PolynomialOptions, SampledOptions, TADIC_PRECISION_FAILURE, TadicImage,
    TadicOptions, TadicSeries, TadicTerminals, TadicVariants, add_series, expand_coefficient,
    is_precision_failure, scale_series,
};
pub use ordered_reduction::{commit_resume, set_resume_caller_commit, take_resume_storage_stop};
pub(crate) use reducer::{
    CacheCensus, CacheWeight, GuardedConditionBudget, ReductionRequest, SharedCacheBudget,
    accumulate_master_in_request, coefficient_cache_weight, convolve_factor_expansion_in_request,
};
pub use reducer::{DepthFirstArtifactReduction, OrderedArtifactReduction, Reducer};
pub use strategy::ReductionStrategy;

#[cfg(test)]
pub(crate) mod stopping;

#[cfg(test)]
mod tests;
