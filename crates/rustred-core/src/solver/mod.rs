//! Compact, source-directed port of SpIRed's sector solver.
//!
//! This subsystem implements the reference search algorithm over Symbolica's
//! native polynomial and sparse-linear-algebra types. Family preparation and
//! artifact publication remain outside its per-row hot path. A sector search
//! result is not, by itself, a certified family-closing artifact.

pub mod bridge;
mod candidate_reduction;
#[cfg(feature = "capacity-dispatch")]
mod capacity;
mod case;
mod cuts;
mod discovery;
mod discovery_strategy;
mod error;
pub(crate) mod exception;
mod execution;
mod geometry;
mod index;
mod instantiate;
pub mod litered;
mod numeric;
mod precondition;
pub mod region_probe;
mod row;
mod search;
mod sector;
pub mod sector_box;
mod seed;
mod source;
mod table_export;
pub mod tangent_sweep;

use std::time::{Duration, Instant};

use crate::family::IntegralFamily;

pub(crate) use instantiate::{
    canonicalize as canonicalize_source_port, instantiate as instantiate_source_port,
    instantiate_polynomial as instantiate_polynomial_source_port,
    translate as translate_source_port,
};

pub(crate) use candidate_reduction::owner_step;
pub use candidate_reduction::{
    BoundOwnerOverlay, BoundOwnerSearch, CandidateCacheRepresentation, CandidateDecomposition,
    CandidateDomainRouteCover, CandidateDomainRouteError, CandidateDomainRouteEvent,
    CandidateDomainRouteFailure, CandidateDomainRouteLimits, CandidateDomainRouteOptions,
    CandidateDomainRouteStats, CandidateEntryAdmission, CandidateFamilyAdmission,
    CandidateGuardedCacheError, CandidateIntegralIdentity, CandidateOrderedPhaseKind,
    CandidateOrderedReduction, CandidateOrderedReductionProgress, CandidateOwnerContext,
    CandidateOwnerInput, CandidateOwnerPrograms, CandidateOwnerRoute, CandidateOwnerScope,
    CandidateReachabilityReport, CandidateReducer, CandidateReductionError,
    CandidateRoutedActivity, CandidateRoutedApplicationEnvelope, CandidateRoutedApplicationEvent,
    CandidateRoutedApplicationMetrics, CandidateRoutedApplicationObserver,
    CandidateRoutedApplicationPhase, CandidateRoutedApplicationSnapshot,
    CandidateRoutedApplicationStatistics, CandidateRoutedApplicationStatus,
    CandidateRoutedCacheCensus, CandidateRoutedCacheExportStatistics, CandidateRoutedCachePolicy,
    CandidateRoutedCacheStatistics, CandidateRoutedCampaignError, CandidateRoutedCampaignFailure,
    CandidateRoutedCampaignReport, CandidateRoutedCampaignSnapshot, CandidateRoutedCompletedDelta,
    CandidateRoutedCompletedTrace, CandidateRoutedCompletedTraceError,
    CandidateRoutedCompletedTraceLimits, CandidateRoutedCompletionSource,
    CandidateRoutedComplexity, CandidateRoutedDeltaExportLimits, CandidateRoutedError,
    CandidateRoutedFrontier, CandidateRoutedFrontierReason, CandidateRoutedFrontierSample,
    CandidateRoutedGeneratedBaseline, CandidateRoutedIdentity, CandidateRoutedKeyDegrees,
    CandidateRoutedObservationOptions, CandidateRoutedObserverControl,
    CandidateRoutedObserverFault, CandidateRoutedObserverStatus,
    CandidateRoutedPersistentCacheStatistics, CandidateRoutedReduction,
    CandidateRoutedSelectionIdentity, CandidateRoutedStoredState, CandidateRoutedTerminalProgress,
    CandidateRoutedTraceCensus, CandidateRoutedTraceCensusLimits, CandidateRoutedTraceReport,
    CandidateRoutedWork, CandidateRoutedWorkBudget, CandidateRoutedWorkRef,
    CandidateRoutedWorkerPool, CandidateStatistics, CandidateTraceLimits, CandidateTraceReport,
    CandidateUnitMassProgram, DeferredCandidateOwnerDescriptor, DeferredCandidateOwnerLoader,
    DeferredCandidateOwnerPrograms, DeferredCandidateOwnerStatistics, DomainPowerBounds,
    DomainPowerError, DomainPowerExtrema, DomainPowerSummary, EntryWitnessError,
    EntryWitnessLimits, EntryWitnessOutcome, FactorCensusLimits, FactorCensusRole,
    FiniteRootAdmission, OrderedRouteLayering, OwnerAppliedCellRefinement, OwnerAppliedError,
    OwnerAppliedEvent, OwnerAppliedFailure, OwnerAppliedLimits, OwnerAppliedNonzero,
    OwnerAppliedProblem, OwnerAppliedProblemKind, OwnerAppliedStats, OwnerAppliedSuccessor,
    OwnerDomainAttemptLimits, OwnerDomainMatchDisposition, OwnerDomainMatchError,
    OwnerDomainMatchFailure, OwnerDomainMatchLimits, OwnerDomainMatchPiece, OwnerDomainMatchStats,
    OwnerDomainPredicate, OwnerDomainRefinementAxes, OwnerDomainScope, OwnerFactorCensus,
    OwnerFeedbackError, OwnerFeedbackPolicy, OwnerGuardedDomain, OwnerGuardedError,
    OwnerGuardedEvent, OwnerGuardedFailure, OwnerGuardedImage, OwnerGuardedLimits,
    OwnerGuardedResidualKind, OwnerGuardedStats, OwnerGuardedSuccessor, OwnerOverlayLimits,
    OwnerOverlayMetadata, OwnerOverlayUsage, OwnerSuccessorError, OwnerSuccessorFailure,
    OwnerSuccessorLimits, OwnerSuccessorRegion, OwnerSuccessorStats, OwnerSuccessorTransition,
    RootAdmissionError, RootRegionInput, RoutedCandidateApplication, RoutedCandidateLimits,
    RoutedCandidateReducer, UnresolvedPolicy, pick_entry_intersection_witness,
};
pub(crate) use candidate_reduction::{LazyRhs, PreparedTerm, RuleBodyLoader, SharedPolynomials, StreamedRule, TermInterner};
pub use case::{
    AffineCase, AffineGeometryError, AffineIntersection, Case, CaseIntersectionBudget,
    CaseIntersectionError, CaseIntersectionFailure, CaseIntersectionLimits, CaseIntersectionResult,
    CaseIntersectionStats, CaseRefinement, CaseRefinementStats, CaseResolution,
    CaseResolutionReason, CoordinateCase, DeferredRegion, GraphDependent, ModularCheck,
    StuckBranchChecks, UnsupportedBranchPolicy,
};
pub(crate) use case::{AffineRestrictionChart, canonical_equalities};
pub use cuts::{LinearCutError, LinearCutPreparation, LinearCutRule, prepare_linear_cuts};
pub use discovery::{
    CoefficientVariableOrder, DiscoveryStats, MaterializationEvent, SymbolicExactBackend,
    sampled_max_box,
};
#[cfg(feature = "reconstruction")]
pub use discovery::{
    ProjectedSourceWeightError, ProjectedSourceWeightEvent, ProjectedSourceWeightLimits,
    ProjectedSourceWeightProposal, reconstruct_projected_source_weights,
    select_projected_source_circuit,
};
pub use discovery_strategy::{
    SectorVisitOrder, SourceDiscoveryStrategy, SourceRowFeature, SourceRowFeatures,
    SourceRowPriority, SourceVisitOrder,
};
pub use error::SolverError;
pub use exception::{
    ExceptionError, ExceptionalConditions, GuardReport, GuardRoute, GuardRouteTaken,
    NativeGuardTry, extract_exceptions, extract_exceptions_content, extract_exceptions_routed,
    extract_exceptions_two_sided,
};
pub use execution::{
    SectorCompleted, SectorExecutionError, SectorExecutor, SectorExecutorBuildError,
    SectorScheduling, SharedSectorSnapshot,
};
pub use geometry::GeometryError;
pub use index::{Integral, IntegralOrder, Power, PowerError};
pub use numeric::{NumericResult, NumericStats, NumericalExactBackend, SYMMETRY_ROW};
pub(crate) use precondition::PreconditionProvenance;
pub use precondition::{precondition, precondition_with_variable_order};
pub use row::{ExactRow, PolynomialRow, Row, Term};
pub use search::{
    ProofCapture, RuleCandidate, SearchEvent, SearchOptions, SearchStats, SectorConfig,
    SectorSolver, SeedSource, StudyRow, TraceStudy, with_proof_capture,
};
pub use sector::{
    CaseQueue, CaseQueueEvent, CaseQueueSolution, CaseQueueStats, CoverRule, DeferredExitScan,
    DeferredSectorSolution, FiniteCaseLimits, FiniteCasePolicy, FiniteRetentionError,
    NumericEndpoints, RuleDispatchPolicy, SectorDeferredRegion, SectorDomainSolution, SectorEvent,
    SectorPhase, SectorRule, SectorRuleParent, SectorSolution, SectorSolveError,
    SectorSolveOptions, SectorStats, deferred_exit_scan,
};
pub use sector::{
    RulePortfolioTrigger, RuleQualityFeature, RuleQualityPriority, RuleQualityThreshold,
    RuleSelectionPolicy, RuleSelectionStats, RuleTrialBudget, RuleTrialDescriptor, RuleTrialLimits,
    RuleTrialOutcome, RuleTrialStats, RuleTrialSummary,
};
pub use seed::{
    CaseSeedSchedule, ScheduledSeeds, Seed, SeedLayerCap, SeedRecipe, SeedSchedule, Seeds,
    ShellSeedSource, explicit_seeds, seed_recipe_override, with_explicit_seeds, with_seed_recipe,
};
pub use source::SourceSystem;
pub use table_export::{BasisDerivation, FrameEntry, OriginalEntry, RuleFrame};

/// Aggregate diagnostics returned by the topology-neutral family solver.
///
/// This is intentionally a diagnostic surface rather than an authenticated
/// closing artifact. Callers provide the family and an explicit sector
/// manifest; no topology names or built-in fixtures are consulted. A future
/// artifact publisher can consume the per-sector solutions directly while
/// retaining the same generic entry point.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FamilySolveSummary {
    pub sectors: usize,
    pub solved_sectors: usize,
    pub rules: usize,
    pub finite_residuals: usize,
    pub elapsed: Duration,
}

/// Failure while preparing or executing a generic family solve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FamilySolveError {
    Resources(symbolica::utils::resources::ResourceLimitError),
    Source(String),
    Executor(String),
    Execution(String),
}

impl std::fmt::Display for FamilySolveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resources(error) => error.fmt(formatter),
            Self::Source(error) => write!(formatter, "source preparation failed: {error}"),
            Self::Executor(error) => write!(formatter, "sector executor failed: {error}"),
            Self::Execution(error) => write!(formatter, "family sector solve failed: {error}"),
        }
    }
}

impl std::error::Error for FamilySolveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Resources(error) => Some(error),
            _ => None,
        }
    }
}

/// Solve an explicitly supplied sector manifest for any authenticated family.
///
/// The source system and sector executor are shared exactly as in the
/// production lanes. This helper deliberately does not infer or dispatch on
/// topology names; callers may construct the manifest from their own input
/// schema (including four-loop and higher-loop families) and choose worker and
/// search settings independently. The returned counts are discovery
/// diagnostics only and do not certify closure or publish an artifact.
pub fn solve_family<const N: usize>(
    family: &IntegralFamily,
    sectors: &[[bool; N]],
    workers: usize,
    config: SectorConfig<N>,
    options: SectorSolveOptions,
) -> Result<FamilySolveSummary, FamilySolveError> {
    symbolica::utils::resources::checkpoint().map_err(FamilySolveError::Resources)?;
    if !crate::arity::fits_storage(family.denominator_count(), N)
        || sectors.iter().any(|sector| {
            sector[family.denominator_count()..]
                .iter()
                .any(|active| *active)
        })
    {
        return Err(FamilySolveError::Source(format!(
            "family has {} denominators but the sector manifest has arity {N}",
            family.denominator_count()
        )));
    }
    if sectors.is_empty() {
        return Ok(FamilySolveSummary::default());
    }
    let started = Instant::now();
    let sources = SourceSystem::from_family(family).map_err(|error| {
        match crate::reduction::resource_limit_error(&error) {
            Some(resource) => FamilySolveError::Resources(resource.clone()),
            None => FamilySolveError::Source(error.to_string()),
        }
    })?;
    let executor = SectorExecutor::new(workers)
        .map_err(|error| FamilySolveError::Executor(error.to_string()))?;
    let completed = executor
        .map(&sources, sectors, &config, options, |completed| {
            Ok::<_, std::convert::Infallible>((
                completed.solution.rules.len(),
                completed.solution.finite_residuals.len(),
            ))
        })
        .map_err(
            |error| match crate::reduction::resource_limit_error(&error) {
                Some(resource) => FamilySolveError::Resources(resource.clone()),
                None => FamilySolveError::Execution(error.to_string()),
            },
        )?;
    let (rules, finite_residuals) = completed.into_iter().fold(
        (0usize, 0usize),
        |(rules, residuals), (sector_rules, sector_residuals)| {
            (
                rules.saturating_add(sector_rules),
                residuals.saturating_add(sector_residuals),
            )
        },
    );
    symbolica::utils::resources::checkpoint().map_err(FamilySolveError::Resources)?;
    Ok(FamilySolveSummary {
        sectors: sectors.len(),
        solved_sectors: sectors.len(),
        rules,
        finite_residuals,
        elapsed: started.elapsed(),
    })
}

#[cfg(test)]
mod tests;
