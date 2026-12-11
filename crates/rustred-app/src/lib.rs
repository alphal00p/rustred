mod application;
pub use application::family_candidates_on_executor;
/// The p library on disk and in vakint (plan M2 section 4).
pub use application::propagator;
pub use application::{
    CacheLookupBudgetPolicy, CachePreparationBackend, CachePreparationCapabilities,
    CachePreparationOptions, CachePreparationPrimerBudget, CachePreparationReport,
    CachePreparationResolvedOptions, CachePreparationStatus, CachePreparationTarget,
    CachePreparationWorkload, CacheSaveMode, CacheSaveOptions, CacheSaveReport,
    CandidateApplicationCache, CandidateCachePreparationBackend, ClosedApplicationCache,
    ClosedCachePreparationBackend, NativeApplicationCache, NativeCachePreparationBackend,
    NativeCacheProgram, prepare_application_cache,
};
pub use application::{
    CandidateArtifact, CandidateArtifactPage, CandidateGenerationEvents, CandidateGenerationJob,
    CandidateGenerationSession, CandidateGenerationSnapshot, CandidateGenerationState,
    CandidateTerminalNormalization, CandidateTerminalNormalizationLimits,
};
pub use application::{
    DEFAULT_CERTIFICATE_PRIME, LimitsSpec, SECTOR_BOX_ARITIES, SECTOR_BOX_REDUCE_REPORT_SCHEMA,
    SECTOR_BOX_REDUCE_SPEC_SCHEMA, SectorBoxReduceOutcome, SectorBoxReduceSpec, SeedingSpec,
    TubeSpec, rejected_file_name, sector_box_reduce, solution_file_name,
};
pub use application::{EntryPowerBudget, FiniteEntryDomain, entry_domain_plan};
pub use application::{
    FiniteDemandMode, FiniteDemandPolicy, FiniteDemandRunRequest, FiniteDemandRunResult,
    inspect_finite_demand, inspect_finite_demand_with_policy, publish_finite_demand_with_progress,
    run_finite_demand_with_progress, run_finite_demand_with_work_progress,
};
pub use application::{
    LITERED_REDUCE_OUTPUT_SCHEMA, LITERED_REDUCE_SPEC_SCHEMA, LiteRedReduceSpec, litered_reduce,
};
pub use application::{
    MasterNormalizationProfile, MasterReductionArtifact, MasterReductionOperation,
    MasterReductionOptions, MasterRefinementStrategy, MasterSectorSymmetryPolicy,
    load_master_reduction, load_master_reduction_with_policy, load_master_relation_session,
    load_master_relation_session_with_policy, master_import_proved_refinement,
    master_publish_partial_refinement, master_recover_interrupted_refinement,
    master_reduce_saved_campaign, master_reduction_inspect, master_reduction_inspect_with_policy,
    master_refine_published_artifact,
};
pub use application::{
    NativePackSnapshot, PreparedSavedApplication, SAVED_APPLICATION_LAYER_SCHEMA,
    SAVED_APPLICATION_LAYER_TABLE_MAGIC, SAVED_APPLICATION_SCHEMA, SavedApplicationCacheBundle,
    SavedApplicationCacheBundleWriter, SavedApplicationCacheCopyStatistics,
    SavedApplicationCacheFile, SavedApplicationCacheFileIdentity, SavedApplicationCacheFileLimits,
    SavedApplicationCacheFileOptions, SavedApplicationCacheFileStatistics,
    SavedApplicationCacheFileWriter, SavedApplicationCacheLookupOutcome, SavedApplicationCachePack,
    SavedApplicationCachePackLimits, SavedApplicationCachePackStatistics,
    SavedApplicationCacheWriter, SavedApplicationComposeOptions, SavedApplicationComposeOutcome,
    SavedApplicationConsumerLimits, SavedApplicationDomain, SavedApplicationEntryCoveragePolicy,
    SavedApplicationIntegral, SavedApplicationLayer, SavedApplicationLayerBase,
    SavedApplicationLayerClassCount, SavedApplicationLayerComposition, SavedApplicationLayerDigest,
    SavedApplicationLayerMaster, SavedApplicationLayerMinimality, SavedApplicationLayerRow,
    SavedApplicationLayerUnreduced, SavedApplicationMinimalityScope, SavedApplicationOptions,
    SavedApplicationPreparationStatistics, SavedApplicationProduct,
    SavedApplicationProductChartStatistics, SavedApplicationProductStatistics,
    SavedApplicationReadOnlyCache, SavedApplicationReduction, SavedApplicationRuleProvenance,
    SavedApplicationRunningCache, SavedApplicationRunningCacheBase,
    SavedApplicationRunningCacheControl, SavedApplicationRunningCacheOptions,
    SavedApplicationRunningCacheReport, SavedApplicationRunningCacheSnapshot,
    SavedApplicationTerminalComposition, SavedApplicationWitness, SavedApplicationWitnessKind,
    compose_saved_application_layer, export_saved_application,
    export_saved_application_with_policy, layer_minimality_claim, load_saved_application,
    load_saved_application_with_policy, parse_layer_coefficient, prepare_saved_application,
    prepare_saved_application_with_policy, saved_application_arity,
    saved_application_arity_with_policy, saved_application_boundary_witnesses,
    saved_application_domains, saved_application_domains_with_policy,
    saved_application_identity_layer, saved_application_layer_base,
    saved_application_observation_document,
};
pub use application::{
    OwnerDomainWalkCensusSource, OwnerDomainWalkInventory, OwnerDomainWalkInventoryOptions,
    owner_domain_walk_inventory,
};
pub use application::{
    PreparedSavedIntegralEquations, SavedApplicationMinimalityReference,
    TerminalEquationReductionFailure, prepare_saved_integral_equations,
};
/// bebe-cert / batch 6: exact per-rule certificates of a saved Custom owner payload (`rustred p-certify`).
pub use application::{
    RULE_CERTIFICATE_SCHEMA, RULE_CERTIFICATE_STATEMENT, RuleCertificateOptions,
    RuleCertificateSummary, rule_certificates,
};
pub use application::{
    SAVED_ROUTE_PREPARATION_FILE, SAVED_ROUTE_PREPARATION_SCHEMA, SavedRouteAddon,
    SavedRoutePreparation, SavedRoutePreparationSource, check_saved_application_route_addon,
    load_saved_application_with_route_addon, write_saved_application_route_addon,
};
pub use application::{
    TangentSweepMode, TangentSweepOutcome, tangent_sweep, tangent_sweep_with,
    tangent_sweep_with_series,
};
#[cfg(feature = "layer-test-support")]
#[doc(hidden)]
pub use application::{saved_application_layer_tests, saved_application_unit_tests};
/// Native family entry for embedded hosts; no source-text round trip.
pub use rustred::family::IntegralFamily as NativeIntegralFamily;
#[cfg(feature = "cli")]
mod cli;
#[cfg(test)]
mod test_gates;

pub use application::{
    OWNER_DOMAIN_WALK_AMENDMENT_MAX_BYTES, OWNER_DOMAIN_WALK_AMENDMENT_SCHEMA,
    OWNER_DOMAIN_WALK_CHECKPOINT_FORMAT, OWNER_DOMAIN_WALK_CHECKPOINT_MANIFEST_MAX_BYTES,
    OWNER_DOMAIN_WALK_CHECKPOINT_SCHEMA, OWNER_DOMAIN_WALK_EPOCH_SEMANTICS_VERSION,
    OWNER_DOMAIN_WALK_FINITE_REPLAY_VERSION, OWNER_DOMAIN_WALK_RESCUE_PLAN_SCHEMA,
    OWNER_DOMAIN_WALK_SCOPE_EXTENSION_SCHEMA, OWNER_DOMAIN_WALK_SEMANTICS_VERSION,
    OWNER_DOMAIN_WALK_VERIFY_SCHEMA, OwnerDomainMatchRequest, OwnerDomainMatchResult,
    OwnerDomainScanRequest, OwnerDomainScanResult, OwnerDomainWalkAmendment,
    OwnerDomainWalkApplySubdivision, OwnerDomainWalkCheckpointOptions,
    OwnerDomainWalkEpochDispatchPolicy, OwnerDomainWalkEpochInspectorLookup,
    OwnerDomainWalkEpochPublicationOrder, OwnerDomainWalkFiniteReplayLimits,
    OwnerDomainWalkFrontierPolicy, OwnerDomainWalkG2ResidualAnchors,
    OwnerDomainWalkPublicationPolicy, OwnerDomainWalkRecords, OwnerDomainWalkRequest,
    OwnerDomainWalkRescuePlan, OwnerDomainWalkRescuePlanOptions, OwnerDomainWalkRescueScope,
    OwnerDomainWalkResult, OwnerDomainWalkSchedulingPolicy, OwnerDomainWalkVerifyMutation,
    OwnerDomainWalkVerifyOptions, OwnerDomainWalkVerifyReferenceLevers,
    OwnerDomainWalkVerifyReinspect, OwnerDomainWalkVerifyScope, OwnerGuardedApplyRequest,
    OwnerGuardedApplyResult, RoutedCampaignRequest, RoutedCampaignResult, RoutedEntryWitnessLimits,
    RoutedEntryWitnessProposal, RoutedEntryWitnessRoundResult, RoutedEntryWitnessStats,
    RoutedFeedbackFixedResidualPolicy, RoutedFeedbackNomination, RoutedFeedbackOptions,
    RoutedFeedbackRoundResult, RoutedFeedbackSession, owner_domain_match_with_progress,
    owner_domain_scan_with_progress, owner_domain_walk_rescue_plan,
    owner_domain_walk_verify_closure, owner_domain_walk_with_progress,
    owner_guarded_apply_with_progress, routed_campaign_with_progress,
};
pub use rustred::persistence::{BinaryIoLimits, equivalent_generated_programs};

pub use application::{
    AppError, AppErrorKind, ArtifactLoadLimits, CANDIDATE_BUNDLE_SCHEMA,
    CANDIDATE_CERTIFICATION_SCHEMA, CampaignPlanRequest, CampaignPlanResult,
    CampaignPreflightRequest, CampaignPreflightResult, CandidateBundleInspection,
    CandidateBundleLimits, CandidateBundleResult, CandidateCaseInspection,
    CandidateCertificationRequest, CandidateCertificationResult, CandidateCheckpointOptions,
    CandidateCoefficientInspection, CandidateCoordinateGroups, CandidateDegreeRow,
    CandidateDiscoveryStrategy, CandidateDomainOverlayLoadLimits, CandidateExactBackend,
    CandidateFixedAxisInspection, CandidateIntegralInspection, CandidateIntegralOrder,
    CandidateOrderDirection, CandidateOwnerBundle, CandidateOwnerLoadLimits,
    CandidateProgramInspection, CandidateProgramInspectionOptions, CandidateRowFeature,
    CandidateRowPriority, CandidateRuleInspection, CandidateRulePortfolio,
    CandidateRulePortfolioTrigger, CandidateRuleQualityFeature, CandidateRuleQualityPriority,
    CandidateRuleQualityThreshold, CandidateRuleTrialLimits, CandidateSectorInspection,
    CandidateSectorPriority, CandidateSourcePriority, CandidateSourceSupportInspection,
    CandidateSourceSupportOptions, CandidateSourceVisitPlan, CandidateTermInspection,
    CaseIntersectionLimits, CheckedPriorityOwnerExport, ClosingArtifactGenerateRequest,
    ClosingArtifactGenerateResult, ClosingArtifactInspectRequest, ClosingArtifactInspectResult,
    ClosingArtifactReduceRequest, ClosingArtifactReduceResult, ClosingFamilySelector,
    DeriveRequest, DeriveResult, ExactMasterCoefficient, FAMILY_CANDIDATES_SCHEMA,
    FAMILY_CLOSE_SCHEMA, FOUNDRY_CAMPAIGN_MEASUREMENTS_SCHEMA,
    FOUNDRY_WAVE_CAMPAIGN_MEASUREMENTS_SCHEMA, FOUNDRY_WAVE_CAMPAIGN_REPORT_SCHEMA,
    FamilyCandidatesRequest, FamilyCloseGenerationStage, FamilyCloseProgress, FamilyCloseRequest,
    FamilyCloseResult, FamilySolveRequest, FamilySolveResult, FiniteCaseLimits, FiniteCasePolicy,
    FoundryCampaignCensus, FoundryCampaignCoverageObstruction, FoundryCampaignCoverageStatus,
    FoundryCampaignNeedsRefinementReason, FoundryCampaignOperationalLimit, FoundryCampaignProgress,
    FoundryCampaignRunRequest, FoundryCampaignRunResult, FoundryCampaignSnapshot,
    FoundryCampaignStop, FoundryCampaignTaskLocation, FoundryCampaignTaskLocationKind,
    FoundryWaveCampaignRunRequest, FoundryWaveCampaignRunResult, InputFormat,
    K6OrbitCampaignProgress, K6OrbitCampaignState, K6WaveCampaignProgress, K6WaveCampaignState,
    MAX_CANDIDATE_BUNDLE_BYTES, MAX_CLOSING_RULE_APPLICATIONS, MAX_FOUNDRY_CAMPAIGN_PROBES,
    MAX_INPUT_BYTES, MAX_OUTPUT_BYTES, ParseClosingFamilySelectorError, ParseInputFormatError,
    ParseRelationSelectionError, RelationSelection, SectorFailurePolicy, SourcePortLimits,
    campaign_plan, campaign_preflight, certify_candidates, certify_candidates_with_progress,
    closing_artifact_generate, closing_artifact_inspect, closing_artifact_reduce, derive,
    encode_checked_priority_owner, encode_checked_priority_owner_with_policy,
    encode_generated_candidate_sector, encode_generated_domain_overlay, family_candidates,
    family_candidates_with_progress, family_close, family_close_with_progress, family_solve,
    foundry_campaign_run, foundry_campaign_run_with_progress, foundry_wave_campaign_run,
    foundry_wave_campaign_run_with_progress, inspect_generated_candidate_bundle,
    inspect_generated_candidate_program, inspect_generated_candidate_source_support,
    load_generated_candidate_bundle, load_generated_candidate_bundle_with_admission,
    load_generated_candidate_checkpoint, load_generated_candidate_owners,
    load_generated_candidate_owners_with_preferences, load_generated_domain_overlay,
    validate_domain_overlay_ingress, with_replayed_candidate_rule_circuits,
};

/// Run the command-line adapter and return its stable process exit code.
#[cfg(feature = "cli")]
pub fn cli_main_entry() -> i32 {
    cli::main_entry()
}

#[cfg(feature = "cli")]
pub fn preparation_monitor_main_entry() -> i32 {
    cli::preparation_monitor_main_entry()
}

/// Shared admission for the dynamic campaign entry points. Their persisted
/// representation is bounded by [`rustred::MAX_CAMPAIGN_ARITY`] coordinates
/// independently of the finite reducer's larger explicit arities.
pub(crate) fn ensure_runtime_arity(arity: usize) -> Result<(), AppError> {
    let limit = rustred::MAX_CAMPAIGN_ARITY;
    if arity > limit || !rustred::compiled_runtime_arities().contains(&arity) {
        return Err(AppError::input(format!(
            "campaign arity {arity} is not compiled; registered arities at most {limit} are {:?}",
            rustred::compiled_runtime_arities()
                .iter()
                .filter(|&&n| n <= limit)
                .collect::<Vec<_>>()
        )));
    }
    Ok(())
}
