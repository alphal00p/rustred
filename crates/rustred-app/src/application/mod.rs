pub(crate) mod atomic_file;
mod cache_preparation;
pub use cache_preparation::{
    CacheLookupBudgetPolicy, CachePreparationBackend, CachePreparationCapabilities,
    CachePreparationOptions, CachePreparationPrimerBudget, CachePreparationReport,
    CachePreparationResolvedOptions, CachePreparationStatus, CachePreparationTarget,
    CachePreparationWorkload, CacheSaveMode, CacheSaveOptions, CacheSaveReport,
    CandidateApplicationCache, CandidateCachePreparationBackend, ClosedApplicationCache,
    ClosedCachePreparationBackend, NativeApplicationCache, NativeCachePreparationBackend,
    NativeCacheProgram, prepare_application_cache,
};
mod campaign {
    pub(super) mod foundry;
    pub(super) mod foundry_wave;
    pub(super) mod plan;
    pub(super) mod preflight;
}
mod candidate_bundle;
mod litered;
pub use litered::{
    LITERED_REDUCE_OUTPUT_SCHEMA, LITERED_REDUCE_SPEC_SCHEMA, LiteRedReduceSpec, litered_reduce,
};
mod closing;
mod derive;
mod entry_domain;
mod error;
pub use entry_domain::{EntryPowerBudget, FiniteEntryDomain, entry_domain_plan};
mod family_close;
mod family_solve;
pub(crate) mod generation_progress;
mod input;
mod lowering;
mod master_reduction;
pub(crate) mod memory;
pub use master_reduction::{
    MasterNormalizationProfile, MasterReductionArtifact, MasterReductionOperation,
    MasterReductionOptions, MasterRefinementStrategy, MasterSectorSymmetryPolicy,
    load_master_reduction, load_master_reduction_with_policy, load_master_relation_session,
    load_master_relation_session_with_policy, master_import_proved_refinement,
    master_publish_partial_refinement, master_recover_interrupted_refinement,
    master_reduce_saved_campaign, master_reduction_inspect, master_reduction_inspect_with_policy,
    master_refine_published_artifact,
};
mod model;
mod options;
mod producer;
pub mod propagator;
mod resource_policy;
mod routed_campaign;
pub use routed_campaign::finite_demand::lifecycle::{
    FiniteDemandMode, FiniteDemandPolicy, FiniteDemandRunRequest, FiniteDemandRunResult,
    inspect_finite_demand, inspect_finite_demand_with_policy, publish_finite_demand_with_progress,
    run_finite_demand_with_progress, run_finite_demand_with_work_progress,
};
mod saved_application;
mod sector_box;
mod sector_box_merge;
mod tangent_sweep;
pub use routed_campaign::{
    OwnerDomainWalkCensusSource, OwnerDomainWalkInventory, OwnerDomainWalkInventoryOptions,
    owner_domain_walk_inventory,
};
pub use routed_campaign::{
    PreparedSavedIntegralEquations, TerminalEquationReductionFailure,
    prepare_saved_integral_equations,
};
#[cfg(feature = "layer-test-support")]
pub use saved_application::layer_tests as saved_application_layer_tests;
#[cfg(feature = "layer-test-support")]
pub use saved_application::tests as saved_application_unit_tests;
pub use saved_application::{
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
    SavedApplicationLayerUnreduced, SavedApplicationMinimalityReference,
    SavedApplicationMinimalityScope, SavedApplicationOptions,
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
pub use saved_application::{
    SAVED_ROUTE_PREPARATION_FILE, SAVED_ROUTE_PREPARATION_SCHEMA, SavedRouteAddon,
    SavedRoutePreparation, SavedRoutePreparationSource, check_saved_application_route_addon,
    load_saved_application_with_route_addon, write_saved_application_route_addon,
};
pub use sector_box::{
    DEFAULT_CERTIFICATE_PRIME, LimitsSpec, SECTOR_BOX_ARITIES, SECTOR_BOX_REDUCE_REPORT_SCHEMA,
    SECTOR_BOX_REDUCE_SPEC_SCHEMA, SectorBoxReduceOutcome, SectorBoxReduceSpec, SeedingSpec,
    TubeSpec, rejected_file_name, sector_box_reduce, solution_file_name,
};
pub use tangent_sweep::{
    TangentSweepMode, TangentSweepOutcome, tangent_sweep, tangent_sweep_with,
    tangent_sweep_with_series,
};

pub(crate) use routed_campaign::{
    DIAGNOSTIC_PAUSE_VARIABLE, EPOCH_WALK_CHECKPOINT_FORMAT, EPOCH_WALK_CHECKPOINT_SCHEMA,
    guarded_limits_from_json,
};
pub use routed_campaign::{
    MAX_WALK_WORKERS, OWNER_DOMAIN_WALK_AMENDMENT_MAX_BYTES, OWNER_DOMAIN_WALK_AMENDMENT_SCHEMA,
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

pub use candidate_bundle::{
    CANDIDATE_BUNDLE_SCHEMA, CANDIDATE_CERTIFICATION_SCHEMA, CandidateArtifact,
    CandidateArtifactPage, CandidateBundleInspection, CandidateBundleLimits, CandidateBundleResult,
    CandidateCaseInspection, CandidateCertificationRequest, CandidateCertificationResult,
    CandidateCheckpointOptions, CandidateCoefficientInspection, CandidateCoordinateGroups,
    CandidateDegreeRow, CandidateDiscoveryStrategy, CandidateDomainOverlayLoadLimits,
    CandidateExactBackend, CandidateFixedAxisInspection, CandidateGenerationEvents,
    CandidateGenerationJob, CandidateGenerationSession, CandidateGenerationSnapshot,
    CandidateGenerationState, CandidateIntegralInspection, CandidateIntegralOrder,
    CandidateOrderDirection, CandidateOwnerBundle, CandidateOwnerLoadLimits,
    CandidateProgramInspection, CandidateProgramInspectionOptions, CandidateRowFeature,
    CandidateRowPriority, CandidateRuleInspection, CandidateRulePortfolio,
    CandidateRulePortfolioTrigger, CandidateRuleQualityFeature, CandidateRuleQualityPriority,
    CandidateRuleQualityThreshold, CandidateRuleTrialLimits, CandidateSectorInspection,
    CandidateSectorPriority, CandidateSourcePriority, CandidateSourceSupportInspection,
    CandidateSourceSupportOptions, CandidateSourceVisitPlan, CandidateTermInspection,
    CandidateTerminalNormalization, CandidateTerminalNormalizationLimits, CaseIntersectionLimits,
    CheckedPriorityOwnerExport, FAMILY_CANDIDATES_SCHEMA, FamilyCandidatesRequest,
    FiniteCaseLimits, FiniteCasePolicy, MAX_CANDIDATE_BUNDLE_BYTES, RULE_CERTIFICATE_SCHEMA,
    RULE_CERTIFICATE_STATEMENT, RuleCertificateOptions, RuleCertificateSummary,
    SectorFailurePolicy, certify_candidates, certify_candidates_with_progress,
    encode_checked_priority_owner, encode_checked_priority_owner_with_policy,
    encode_generated_candidate_sector, encode_generated_domain_overlay, family_candidates,
    family_candidates_on_executor, family_candidates_with_progress,
    inspect_generated_candidate_bundle, inspect_generated_candidate_program,
    inspect_generated_candidate_source_support, load_generated_candidate_bundle,
    load_generated_candidate_bundle_with_admission, load_generated_candidate_checkpoint,
    load_generated_candidate_owners, load_generated_candidate_owners_with_preferences,
    load_generated_domain_overlay, rule_certificates, validate_domain_overlay_ingress,
    with_replayed_candidate_rule_circuits,
};
pub use error::{AppError, AppErrorKind};
pub use family_close::{
    FAMILY_CLOSE_SCHEMA, FamilyCloseGenerationStage, FamilyCloseProgress, FamilyCloseRequest,
    FamilyCloseResult, family_close, family_close_with_progress,
};
pub use family_solve::{FamilySolveRequest, FamilySolveResult, family_solve};
pub use options::{
    ClosingFamilySelector, InputFormat, ParseClosingFamilySelectorError, ParseInputFormatError,
    ParseRelationSelectionError, RelationSelection,
};
pub use rustred::foundry::artifact::{ArtifactLoadLimits, SourcePortLimits};
pub use rustred::foundry::campaign::{
    FoundryCampaignCensus, FoundryCampaignCoverageObstruction, FoundryCampaignCoverageStatus,
    FoundryCampaignNeedsRefinementReason, FoundryCampaignOperationalLimit, FoundryCampaignProgress,
    FoundryCampaignSnapshot, FoundryCampaignStop, FoundryCampaignTaskLocation,
    FoundryCampaignTaskLocationKind, K6OrbitCampaignProgress, K6OrbitCampaignState,
    K6WaveCampaignProgress, K6WaveCampaignState,
};

/// Natural source-byte default; explicit caller grants and shared resources apply.
pub const MAX_INPUT_BYTES: usize = usize::MAX;
/// Maximum canonical TOML payload except explicitly enlarged candidate bundles.
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024 * 1024;
/// Rule-application template used only when closing reduction diagnostics are enabled.
pub const MAX_CLOSING_RULE_APPLICATIONS: usize = 1_000_000;
/// Application ingress ceiling for one bounded foundry probe program.
pub const MAX_FOUNDRY_CAMPAIGN_PROBES: usize = 4_096;
/// Schema of the optional, nonsemantic foundry timing sidecar.
pub const FOUNDRY_CAMPAIGN_MEASUREMENTS_SCHEMA: &str =
    "rustred.foundry-campaign-measurements.toml.v1";
/// Deterministic report schema for a transactional full-rank wave campaign.
pub const FOUNDRY_WAVE_CAMPAIGN_REPORT_SCHEMA: &str =
    "rustred.foundry-wave-campaign-report.toml.v2";
/// Nonsemantic timing sidecar for a transactional full-rank wave campaign.
pub const FOUNDRY_WAVE_CAMPAIGN_MEASUREMENTS_SCHEMA: &str =
    "rustred.foundry-wave-campaign-measurements.toml.v1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeriveRequest {
    pub source: String,
    pub input_format: InputFormat,
    pub relations: RelationSelection,
    pub n_cores: usize,
}

impl DeriveRequest {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            input_format: InputFormat::Auto,
            relations: RelationSelection::All,
            n_cores: 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CampaignPlanRequest {
    pub source: String,
    pub input_format: InputFormat,
    pub root_id: Option<String>,
}

impl CampaignPlanRequest {
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            input_format: InputFormat::Auto,
            root_id: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CampaignPreflightRequest {
    pub profile: String,
    pub n_cores: usize,
    pub max_memory_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClosingArtifactGenerateRequest {
    pub family: ClosingFamilySelector,
}

impl ClosingArtifactGenerateRequest {
    pub const fn new(family: ClosingFamilySelector) -> Self {
        Self { family }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosingArtifactInspectRequest {
    pub artifact: Vec<u8>,
    /// Caller-owned authentication policy; never obtained from artifact bytes.
    pub load_limits: ArtifactLoadLimits,
}

impl ClosingArtifactInspectRequest {
    pub fn new(artifact: impl Into<Vec<u8>>) -> Self {
        Self {
            artifact: artifact.into(),
            load_limits: ArtifactLoadLimits::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosingArtifactReduceRequest {
    pub artifact: Vec<u8>,
    /// Caller-owned authentication policy, independent of reduction limits.
    pub load_limits: ArtifactLoadLimits,
    pub target_powers: Vec<i64>,
    /// Enables the caller's rule-application diagnostic; ordinary reduction is unbounded.
    pub diagnostics_enabled: bool,
    pub max_rule_applications: usize,
}

impl ClosingArtifactReduceRequest {
    pub fn new(artifact: impl Into<Vec<u8>>, target_powers: impl Into<Vec<i64>>) -> Self {
        Self {
            artifact: artifact.into(),
            load_limits: ArtifactLoadLimits::default(),
            target_powers: target_powers.into(),
            diagnostics_enabled: false,
            max_rule_applications: MAX_CLOSING_RULE_APPLICATIONS,
        }
    }
}

impl CampaignPreflightRequest {
    pub fn new(profile: impl Into<String>, n_cores: usize, max_memory_bytes: u64) -> Self {
        Self {
            profile: profile.into(),
            n_cores,
            max_memory_bytes,
        }
    }
}

/// Owned versioned TOML request for one bounded diagnostic foundry campaign.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundryCampaignRunRequest {
    pub config: String,
}

/// Owned request for one proof-retaining transactional full-rank itinerary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundryWaveCampaignRunRequest {
    pub config: String,
    pub sibling_worker_count: usize,
}

impl FoundryWaveCampaignRunRequest {
    pub fn new(config: impl Into<String>, sibling_worker_count: usize) -> Self {
        Self {
            config: config.into(),
            sibling_worker_count,
        }
    }
}

impl FoundryCampaignRunRequest {
    pub fn new(config: impl Into<String>) -> Self {
        Self {
            config: config.into(),
        }
    }
}

/// Deterministic campaign telemetry and its separate nonsemantic timings.
///
/// The report is diagnostic state, not a closing artifact. Timings are kept
/// in a distinct document so repeated runs remain byte-comparable through
/// [`Self::to_toml`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundryCampaignRunResult {
    report_toml: String,
    measurements_toml: String,
    stop: FoundryCampaignStop,
    census: FoundryCampaignCensus,
    snapshot: FoundryCampaignSnapshot,
    maximum_dimension: usize,
    task_report_ceiling: usize,
}

impl FoundryCampaignRunResult {
    pub(crate) fn new(
        report_toml: String,
        measurements_toml: String,
        stop: FoundryCampaignStop,
        census: FoundryCampaignCensus,
        snapshot: FoundryCampaignSnapshot,
        maximum_dimension: usize,
        task_report_ceiling: usize,
    ) -> Self {
        Self {
            report_toml,
            measurements_toml,
            stop,
            census,
            snapshot,
            maximum_dimension,
            task_report_ceiling,
        }
    }

    pub const fn schema(&self) -> &'static str {
        rustred::foundry::campaign::FOUNDRY_CAMPAIGN_REPORT_SCHEMA
    }

    pub const fn measurements_schema(&self) -> &'static str {
        FOUNDRY_CAMPAIGN_MEASUREMENTS_SCHEMA
    }

    /// Return the deterministic, newline-terminated diagnostic report.
    pub fn to_toml(&self) -> &str {
        &self.report_toml
    }

    /// Return the newline-terminated nonsemantic measurement sidecar.
    pub fn measurements_to_toml(&self) -> &str {
        &self.measurements_toml
    }

    /// Typed terminal reason for this bounded campaign run.
    pub const fn stop(&self) -> FoundryCampaignStop {
        self.stop
    }

    /// Final allocation-free cumulative scheduler census.
    pub const fn census(&self) -> FoundryCampaignCensus {
        self.census
    }

    /// Final detached exact-ledger snapshot.
    pub const fn snapshot(&self) -> &FoundryCampaignSnapshot {
        &self.snapshot
    }

    /// Maximum chart dimension of the exact campaign ledger.
    pub const fn maximum_dimension(&self) -> usize {
        self.maximum_dimension
    }

    /// Configured operational ceiling for cumulative task reports.
    pub const fn task_report_ceiling(&self) -> usize {
        self.task_report_ceiling
    }

    pub fn into_toml(self) -> String {
        self.report_toml
    }

    pub fn into_parts(self) -> (String, String) {
        (self.report_toml, self.measurements_toml)
    }
}

/// Deterministic detached telemetry for a transactional full-rank itinerary.
///
/// A successful complete run additionally owns canonical durable artifact
/// bytes after one cold-load authentication. No live campaign owner or search
/// provenance crosses this boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundryWaveCampaignRunResult {
    report_toml: String,
    measurements_toml: String,
    artifact: Option<Vec<u8>>,
}

impl FoundryWaveCampaignRunResult {
    pub(crate) fn new(
        report_toml: String,
        measurements_toml: String,
        artifact: Option<Vec<u8>>,
    ) -> Self {
        Self {
            report_toml,
            measurements_toml,
            artifact,
        }
    }

    pub const fn schema(&self) -> &'static str {
        FOUNDRY_WAVE_CAMPAIGN_REPORT_SCHEMA
    }

    pub const fn measurements_schema(&self) -> &'static str {
        FOUNDRY_WAVE_CAMPAIGN_MEASUREMENTS_SCHEMA
    }

    pub fn to_toml(&self) -> &str {
        &self.report_toml
    }

    pub fn measurements_to_toml(&self) -> &str {
        &self.measurements_toml
    }

    /// Canonical durable bytes only when all K6 waves published, exact
    /// installation succeeded, and one cold reload reauthenticated them.
    pub fn artifact_bytes(&self) -> Option<&[u8]> {
        self.artifact.as_deref()
    }

    pub fn into_toml(self) -> String {
        self.report_toml
    }

    pub fn into_parts(self) -> (String, String, Option<Vec<u8>>) {
        (self.report_toml, self.measurements_toml, self.artifact)
    }
}

macro_rules! canonical_result {
    ($name:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub struct $name {
            schema: &'static str,
            status: &'static str,
            canonical_toml: String,
        }

        impl $name {
            pub(crate) fn new(
                schema: &'static str,
                status: &'static str,
                canonical_toml: String,
            ) -> Self {
                Self {
                    schema,
                    status,
                    canonical_toml,
                }
            }

            pub const fn schema(&self) -> &'static str {
                self.schema
            }

            pub const fn status(&self) -> &'static str {
                self.status
            }

            /// Return the canonical, newline-terminated TOML document.
            pub fn to_toml(&self) -> &str {
                &self.canonical_toml
            }

            pub fn into_toml(self) -> String {
                self.canonical_toml
            }
        }
    };
}

canonical_result!(DeriveResult);
canonical_result!(CampaignPlanResult);
canonical_result!(CampaignPreflightResult);
canonical_result!(ClosingArtifactInspectResult);

/// Deterministic durable bytes plus the canonical generation metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosingArtifactGenerateResult {
    schema: &'static str,
    status: &'static str,
    canonical_toml: String,
    artifact: Vec<u8>,
}

impl ClosingArtifactGenerateResult {
    pub(crate) fn new(
        schema: &'static str,
        status: &'static str,
        canonical_toml: String,
        artifact: Vec<u8>,
    ) -> Self {
        Self {
            schema,
            status,
            canonical_toml,
            artifact,
        }
    }

    pub const fn schema(&self) -> &'static str {
        self.schema
    }

    pub const fn status(&self) -> &'static str {
        self.status
    }

    /// Canonical metadata describing the generated artifact.
    pub fn to_toml(&self) -> &str {
        &self.canonical_toml
    }

    /// Deterministic immutable closing-artifact encoding.
    pub fn artifact(&self) -> &[u8] {
        &self.artifact
    }

    pub fn into_artifact(self) -> Vec<u8> {
        self.artifact
    }
}

/// One exact coefficient of a typed master integral, with common-scale
/// restoration kept as a separate dimensional-homogeneity monomial.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExactMasterCoefficient {
    master_powers: Vec<i64>,
    unit_mass_coefficient: String,
    common_mass_squared_power: i128,
}

impl ExactMasterCoefficient {
    pub fn master_powers(&self) -> &[i64] {
        &self.master_powers
    }

    pub fn unit_mass_coefficient(&self) -> &str {
        &self.unit_mass_coefficient
    }

    pub const fn common_mass_squared_power(&self) -> i128 {
        self.common_mass_squared_power
    }

    pub(crate) fn new(
        master_powers: Vec<i64>,
        unit_mass_coefficient: String,
        common_mass_squared_power: i128,
    ) -> Self {
        Self {
            master_powers,
            unit_mass_coefficient,
            common_mass_squared_power,
        }
    }
}

/// Canonical reduction document together with its transport-neutral exact
/// master decomposition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosingArtifactReduceResult {
    schema: &'static str,
    status: &'static str,
    canonical_toml: String,
    family_fingerprint: String,
    target_powers: Vec<i64>,
    terms: Vec<ExactMasterCoefficient>,
}

impl ClosingArtifactReduceResult {
    pub(crate) fn new(
        schema: &'static str,
        status: &'static str,
        canonical_toml: String,
        family_fingerprint: String,
        target_powers: Vec<i64>,
        terms: Vec<ExactMasterCoefficient>,
    ) -> Self {
        Self {
            schema,
            status,
            canonical_toml,
            family_fingerprint,
            target_powers,
            terms,
        }
    }

    pub const fn schema(&self) -> &'static str {
        self.schema
    }

    pub const fn status(&self) -> &'static str {
        self.status
    }

    pub fn family_fingerprint(&self) -> &str {
        &self.family_fingerprint
    }

    pub fn target_powers(&self) -> &[i64] {
        &self.target_powers
    }

    pub fn terms(&self) -> &[ExactMasterCoefficient] {
        &self.terms
    }

    pub fn to_toml(&self) -> &str {
        &self.canonical_toml
    }

    pub fn into_toml(self) -> String {
        self.canonical_toml
    }
}

/// Derive canonical, fully parametric IBP/LI relations for one owned request.
///
/// # Panics
///
/// Expected failures are returned as [`AppError`]. RustRed/Symbolica invariant
/// panics are deliberately not caught here. If an outer FFI or coordinator
/// boundary catches an unwind, it must treat the shared runtime as poisoned
/// and reject subsequent work rather than reuse potentially mutated state.
pub fn derive(request: DeriveRequest) -> Result<DeriveResult, AppError> {
    validate_ingress(&request.source)?;
    if request.n_cores == 0 {
        return Err(AppError::input("derive n_cores must be a positive integer"));
    }
    derive::derive_request(request)
}

/// Authenticate and deduplicate the declared roots of one campaign.
///
/// # Panics
///
/// This function follows the panic contract documented on [`derive()`].
pub fn campaign_plan(request: CampaignPlanRequest) -> Result<CampaignPlanResult, AppError> {
    validate_ingress(&request.source)?;
    campaign::plan::plan_request(request)
}

/// Compute the RAM-aware execution-width preflight without starting workers.
///
/// # Panics
///
/// This function follows the panic contract documented on [`derive()`].
pub fn campaign_preflight(
    request: CampaignPreflightRequest,
) -> Result<CampaignPreflightResult, AppError> {
    validate_ingress(&request.profile)?;
    if request.n_cores == 0 {
        return Err(AppError::input(
            "campaign preflight n_cores must be a positive integer",
        ));
    }
    if request.max_memory_bytes == 0 {
        return Err(AppError::input(
            "campaign preflight max_memory_bytes must be positive",
        ));
    }
    campaign::preflight::preflight_request(request)
}

/// Run a bounded diagnostic foundry campaign from strict versioned TOML.
///
/// A successful call may report mathematically incomplete coverage. It never
/// publishes or represents a closing artifact.
///
/// # Panics
///
/// This function follows the panic contract documented on [`derive()`].
pub fn foundry_campaign_run(
    request: FoundryCampaignRunRequest,
) -> Result<FoundryCampaignRunResult, AppError> {
    validate_ingress(&request.config)?;
    campaign::foundry::run_request(request)
}

/// Run a bounded campaign while observing each committed owner-set change.
///
/// Progress callbacks carry only detached scalar telemetry and never expose
/// live-ledger or artifact-publication authority. Callback frequency is a
/// semantic property of the campaign; frontends should throttle presentation
/// independently when revisions arrive rapidly.
pub fn foundry_campaign_run_with_progress(
    request: FoundryCampaignRunRequest,
    observe: impl FnMut(FoundryCampaignProgress),
) -> Result<FoundryCampaignRunResult, AppError> {
    validate_ingress(&request.config)?;
    campaign::foundry::run_request_with_progress(request, observe)
}

/// Run the configured full-rank sectors in atomic same-rank waves.
///
/// A successful return may be incomplete, in which case it owns no artifact
/// bytes. A completely published frontier is installed, deterministically
/// encoded, cold-reloaded once, and returned as canonical durable bytes.
pub fn foundry_wave_campaign_run(
    request: FoundryWaveCampaignRunRequest,
) -> Result<FoundryWaveCampaignRunResult, AppError> {
    validate_ingress(&request.config)?;
    if request.sibling_worker_count == 0 {
        return Err(AppError::input(
            "foundry wave campaign sibling_worker_count must be a positive integer",
        ));
    }
    campaign::foundry_wave::run_request(request)
}

/// Run the full-rank wave itinerary while observing coalesced sibling state.
///
/// Progress values are detached scalar telemetry. The callback runs only on
/// the invoking coordinator thread and cannot acquire live-ledger or wave
/// publication authority.
pub fn foundry_wave_campaign_run_with_progress(
    request: FoundryWaveCampaignRunRequest,
    observe: impl FnMut(K6WaveCampaignProgress),
) -> Result<FoundryWaveCampaignRunResult, AppError> {
    validate_ingress(&request.config)?;
    if request.sibling_worker_count == 0 {
        return Err(AppError::input(
            "foundry wave campaign sibling_worker_count must be a positive integer",
        ));
    }
    campaign::foundry_wave::run_request_with_progress(request, observe)
}

/// Generate and seal one selected closing artifact for this operation.
///
/// The result owns deterministic durable bytes as well as canonical metadata.
pub fn closing_artifact_generate(
    request: ClosingArtifactGenerateRequest,
) -> Result<ClosingArtifactGenerateResult, AppError> {
    closing::generate_request(request)
}

/// Decode, authenticate once, and inspect supplied durable artifact bytes.
pub fn closing_artifact_inspect(
    request: ClosingArtifactInspectRequest,
) -> Result<ClosingArtifactInspectResult, AppError> {
    closing::inspect_request(request)
}

/// Decode once and apply a supplied closing artifact to an exact target.
pub fn closing_artifact_reduce(
    request: ClosingArtifactReduceRequest,
) -> Result<ClosingArtifactReduceResult, AppError> {
    closing::reduce_request(request)
}

pub(super) fn validate_ingress(source: &str) -> Result<(), AppError> {
    symbolica::utils::resources::check_allocation(source.len() as u64).map_err(AppError::resource)
}
