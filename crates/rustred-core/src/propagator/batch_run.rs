//! pbatch1 B3 / B4: the route (B) runner (WS/notes/pbatch1/FORMAT.md, RUNNER_PLAN.md): a plan of joint calls over the
//! right-hand sides of a pool's contributions, deterministic from the contributions alone; a spool of finished
//! right-hand sides, content-addressed by `rhs_digest` and bound to the runner binary (resume, and an identical RHS
//! reduced once); the calls, each ONE `try_reduce_channels` (per-input guards) with a visible one-by-one route after a
//! decline or a failed joint call; and the outcomes: per contribution a new `outcome-<k>/` with `stats.json` and exactly
//! one of `result.rpb` / `error.json`, written only when every right-hand side has its end.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::algebra::Coefficient;
use crate::family::IntegralKey;
use crate::reduction::{
    ModularCommon, OrderedSchedulerOptions, OrderedWeightArithmetic, PolynomialOptions,
    ReductionError, ReductionLimits, SampledOptions,
};

use super::PresentationId;
use super::batch::{
    CONTRIBUTION_FILE, ERROR_FILE, P_BATCH_ERROR_SCHEMA, P_BATCH_STATS_SCHEMA, PBatchArithmetic,
    PBatchContribution, PBatchError, PBatchErrorReason, PBatchErrorRhs, PBatchOptions, PBatchPool,
    PBatchResult, PBatchRhsResult, PBatchRoute, PBatchStats, PBatchStatsCall, PBatchStatsRhs,
    RESULT_FILE, batch_write_error, batch_write_stats,
};
use super::error::PError;
use super::library::{
    PChannelOutcome, PLibrary, PReduction, PReductionRequest, PUncoveredPolicy, p_inputs_digest,
};

/// Several contributions per call (`Across`) or one contribution's right-hand sides per call (`Within`); measurement
/// M1 decides the default (BUILD_SPEC §8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PBatchMode {
    Across,
    Within,
}

/// The schedule of a run: never changes a result's bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PBatchRunOptions {
    /// Right-hand sides per joint call (K cap, default 16).
    pub max_rhs: usize,
    /// Union keys per joint call (`None`: no cap); an RHS above it alone is a call of its own.
    pub max_keys: Option<usize>,
    pub mode: PBatchMode,
    /// The runner's revision and binary sha256 (bound in every result and spool entry).
    pub runner: String,
    pub runner_sha256: String,
    /// The spool root (`pool.json`'s `work` unless overridden).
    pub work: PathBuf,
}

/// One distinct right-hand side of a plan and the contributions that hold it.
#[derive(Clone, Debug, PartialEq)]
pub struct PBatchPlanRhs {
    pub rhs_digest: String,
    pub loops: u8,
    /// Its top presentations (the presentations of its inputs), sorted.
    pub presentations: Vec<u32>,
    pub inputs: usize,
    /// Its distinct (presentation, powers) keys.
    pub keys: usize,
    /// (contribution, position) of every copy.
    pub holders: Vec<(usize, usize)>,
}

/// One planned call: right-hand sides (indices into `PBatchPlan::rhs`) of one loop count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PBatchPlanCall {
    pub id: u64,
    pub loops: u8,
    pub rhs: Vec<usize>,
    pub union_keys: usize,
    pub input_pairs: usize,
}

/// A pool's plan: its contributions (read and verified), the distinct right-hand sides and the calls over those
/// without a spool entry.
pub struct PBatchPlan {
    pub pool_digest: String,
    pub directories: Vec<PathBuf>,
    pub contributions: Vec<PBatchContribution>,
    pub digests: Vec<String>,
    pub rhs: Vec<PBatchPlanRhs>,
    pub calls: Vec<PBatchPlanCall>,
}

/// What a run did, per contribution and per call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PBatchRunReport {
    /// Contributions that got a `result.rpb` / an `error.json` in this run, and those still waiting for right-hand sides.
    pub results: Vec<usize>,
    pub refused: Vec<usize>,
    pub waiting: Vec<usize>,
    pub calls: Vec<PBatchStatsCall>,
}

/// A right-hand side's end in the spool: its result and route, or its own failure.
enum Entry {
    Done {
        result: PBatchRhsResult,
        route: PBatchRoute,
        reason: Option<String>,
        call: u64,
    },
    Failed(PBatchError),
}

/// The spool directory of a loop count and runner binary.
fn spool(options: &PBatchRunOptions, loops: u8) -> PathBuf {
    let binary: String = options.runner_sha256.chars().take(16).collect();
    options
        .work
        .join(format!("{loops}L"))
        .join(binary)
        .join("rhs")
}

fn refused(detail: impl Into<String>) -> PError {
    PError::Unsupported(format!("p-batch: {}", detail.into()))
}

/// `resource` for memory and budget stops, `deterministic` for every other refusal.
pub fn batch_error_reason(error: &PError) -> PBatchErrorReason {
    match error {
        PError::BudgetExceeded { .. }
        | PError::Engine(ReductionError::Resources(_) | ReductionError::AllocationFailure { .. }) => {
            PBatchErrorReason::Resource
        }
        _ => PBatchErrorReason::Deterministic,
    }
}

/// The variant name of an error (`OutsideBox`, `Engine`, ...).
fn error_kind(error: &PError) -> String {
    let debug = format!("{error:?}");
    debug
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("")
        .to_owned()
}

impl PLibrary {
    /// The plan of a pool: reads every contribution (`<root>/<directory>/contribution.rpb`, its digest checked
    /// against the pool's), dedupes the right-hand sides by `rhs_digest`, and cuts those without a spool entry into
    /// calls. Deterministic from the contributions and the options alone.
    pub fn batch_plan(
        &self,
        pool: &PBatchPool,
        root: &Path,
        options: &PBatchRunOptions,
    ) -> Result<PBatchPlan, PError> {
        if pool.library.identity != self.identity() {
            return Err(refused("the pool names another library"));
        }
        let mut plan = PBatchPlan {
            pool_digest: pool.digest(),
            directories: Vec::new(),
            contributions: Vec::new(),
            digests: Vec::new(),
            rhs: Vec::new(),
            calls: Vec::new(),
        };
        let mut by_digest: BTreeMap<String, usize> = BTreeMap::new();
        for member in &pool.contributions {
            let directory = root.join(&member.directory);
            let (contribution, digest) =
                self.batch_read_contribution(&directory.join(CONTRIBUTION_FILE))?;
            if digest != member.digest {
                return Err(refused(format!(
                    "{}: contribution {digest}, the pool says {}",
                    directory.display(),
                    member.digest
                )));
            }
            let index = plan.contributions.len();
            for (position, rhs) in contribution.rhs.iter().enumerate() {
                let rhs_digest = self.batch_rhs_digest(&contribution.options, &rhs.inputs)?;
                let at = *by_digest.entry(rhs_digest.clone()).or_insert_with(|| {
                    let keys: BTreeSet<(u32, &[i64])> = rhs
                        .inputs
                        .iter()
                        .map(|(p, key, _)| (p.0, key.powers()))
                        .collect();
                    let presentations: BTreeSet<u32> =
                        rhs.inputs.iter().map(|(p, ..)| p.0).collect();
                    plan.rhs.push(PBatchPlanRhs {
                        rhs_digest,
                        loops: contribution.options.loops,
                        presentations: presentations.into_iter().collect(),
                        inputs: rhs.inputs.len(),
                        keys: keys.len(),
                        holders: Vec::new(),
                    });
                    plan.rhs.len() - 1
                });
                plan.rhs[at].holders.push((index, position));
            }
            plan.directories.push(directory);
            plan.contributions.push(contribution);
            plan.digests.push(digest);
        }
        // The right-hand sides still to reduce, grouped and ordered deterministically.
        let mut groups: BTreeMap<(u8, Vec<u32>, Option<usize>), Vec<usize>> = BTreeMap::new();
        for (index, rhs) in plan.rhs.iter().enumerate() {
            if spool(options, rhs.loops)
                .join(format!("{}.r", rhs.rhs_digest))
                .exists()
                || spool(options, rhs.loops)
                    .join(format!("{}.e", rhs.rhs_digest))
                    .exists()
            {
                continue;
            }
            let contribution = match options.mode {
                PBatchMode::Across => None,
                PBatchMode::Within => Some(rhs.holders[0].0),
            };
            groups
                .entry((rhs.loops, rhs.presentations.clone(), contribution))
                .or_default()
                .push(index);
        }
        let max_rhs = options.max_rhs.max(1);
        for ((loops, _, _), mut members) in groups {
            members.sort_by(|&a, &b| {
                plan.rhs[b]
                    .inputs
                    .cmp(&plan.rhs[a].inputs)
                    .then_with(|| plan.rhs[a].rhs_digest.cmp(&plan.rhs[b].rhs_digest))
            });
            let mut current: Vec<usize> = Vec::new();
            let mut union: BTreeSet<(u32, Vec<i64>)> = BTreeSet::new();
            let keys_of = |plan: &PBatchPlan, rhs: usize| -> BTreeSet<(u32, Vec<i64>)> {
                let (contribution, position) = plan.rhs[rhs].holders[0];
                plan.contributions[contribution].rhs[position]
                    .inputs
                    .iter()
                    .map(|(p, key, _)| (p.0, key.powers().to_vec()))
                    .collect()
            };
            let flush =
                |plan: &mut PBatchPlan, current: &mut Vec<usize>, union: &mut BTreeSet<_>| {
                    if current.is_empty() {
                        return;
                    }
                    let input_pairs = current.iter().map(|&r| plan.rhs[r].inputs).sum();
                    plan.calls.push(PBatchPlanCall {
                        id: plan.calls.len() as u64,
                        loops,
                        rhs: std::mem::take(current),
                        union_keys: union.len(),
                        input_pairs,
                    });
                    union.clear();
                };
            for member in members {
                let keys = keys_of(&plan, member);
                let over_alone = options.max_keys.is_some_and(|cap| keys.len() > cap);
                let grown = union.union(&keys).count();
                if over_alone
                    || current.len() >= max_rhs
                    || options.max_keys.is_some_and(|cap| grown > cap)
                {
                    flush(&mut plan, &mut current, &mut union);
                }
                if over_alone {
                    current.push(member);
                    union.extend(keys);
                    flush(&mut plan, &mut current, &mut union);
                } else {
                    current.push(member);
                    union.extend(keys);
                }
            }
            flush(&mut plan, &mut current, &mut union);
        }
        Ok(plan)
    }

    /// The template of a contribution's options: the stand-alone request's, one core, no inputs.
    fn batch_template(options: &PBatchOptions) -> PReductionRequest<'static> {
        let common = ModularCommon {
            threads: 1,
            ..Default::default()
        };
        PReductionRequest {
            inputs: Vec::new(),
            arithmetic: match options.arithmetic {
                PBatchArithmetic::Sampled => {
                    OrderedWeightArithmetic::ModularSampled(common, SampledOptions::default())
                }
                PBatchArithmetic::Polynomial => {
                    OrderedWeightArithmetic::ModularPolynomial(common, PolynomialOptions::default())
                }
            },
            scheduler: OrderedSchedulerOptions::with_threads(1),
            step_cache: None,
            uncovered: PUncoveredPolicy::Reject,
            onto_masters: options.onto_masters,
            limits: ReductionLimits::default(),
            inspector: None,
        }
    }

    fn batch_rhs_inputs(
        plan: &PBatchPlan,
        rhs: usize,
    ) -> (
        &PBatchOptions,
        &[(PresentationId, IntegralKey, Coefficient)],
        &str,
    ) {
        let (contribution, position) = plan.rhs[rhs].holders[0];
        let contribution = &plan.contributions[contribution];
        let rhs_entry = &contribution.rhs[position];
        (&contribution.options, &rhs_entry.inputs, &rhs_entry.tag)
    }

    fn batch_entry_of(
        &self,
        plan: &PBatchPlan,
        rhs: usize,
        reduced: Result<PReduction, PError>,
        route: PBatchRoute,
        reason: Option<String>,
        call: u64,
        options: &PBatchRunOptions,
    ) -> Entry {
        let digest = plan.rhs[rhs].rhs_digest.clone();
        match reduced {
            Ok(reduction) => Entry::Done {
                result: PBatchRhsResult {
                    tag: String::new(),
                    rhs_digest: digest,
                    terms: reduction.terms,
                    guards: reduction.nonzero_conditions,
                    outside: reduction.outside_certified,
                    split: false,
                },
                route,
                reason,
                call,
            },
            Err(error) => {
                let (_, inputs, tag) = Self::batch_rhs_inputs(plan, rhs);
                Entry::Failed(PBatchError {
                    schema: P_BATCH_ERROR_SCHEMA.to_owned(),
                    contribution: String::new(),
                    reason: batch_error_reason(&error),
                    rhs: PBatchErrorRhs {
                        tag: tag.to_owned(),
                        rhs_digest: digest,
                    },
                    kind: error_kind(&error),
                    text: error.to_string(),
                    reproduce: self.request_context(inputs).reproduce,
                    bound_gib: None,
                    node_class: None,
                    runner: options.runner.clone(),
                    runner_sha256: options.runner_sha256.clone(),
                })
            }
        }
    }

    /// One call: ONE joint `try_reduce_channels` (K >= 2) or one `reduce` (K = 1); after a decline or a failed joint
    /// call each right-hand side alone (route one_by_one). Never fails as a whole: every right-hand side gets its end.
    fn batch_call(
        &self,
        plan: &PBatchPlan,
        call: &PBatchPlanCall,
        options: &PBatchRunOptions,
    ) -> (Vec<(usize, Entry)>, PBatchStatsCall) {
        let started = std::time::Instant::now();
        let alone = |rhs: usize| -> Result<PReduction, PError> {
            let (contribution_options, inputs, _) = Self::batch_rhs_inputs(plan, rhs);
            self.reduce(PReductionRequest {
                inputs: inputs.to_vec(),
                ..Self::batch_template(contribution_options)
            })
        };
        let mut entries = Vec::with_capacity(call.rhs.len());
        let mut outcome = String::from("alone");
        let (mut walk_seconds, mut guard_seconds) = (0.0, 0.0);
        if call.rhs.len() == 1 {
            let rhs = call.rhs[0];
            entries.push((
                rhs,
                self.batch_entry_of(
                    plan,
                    rhs,
                    alone(rhs),
                    PBatchRoute::Alone,
                    None,
                    call.id,
                    options,
                ),
            ));
        } else {
            let (contribution_options, ..) = Self::batch_rhs_inputs(plan, call.rhs[0]);
            let channels: Vec<_> = call
                .rhs
                .iter()
                .map(|&rhs| Self::batch_rhs_inputs(plan, rhs).1.to_vec())
                .collect();
            let echoes: Vec<_> = channels
                .iter()
                .map(|inputs| p_inputs_digest(inputs))
                .collect();
            let joint = self.try_reduce_channels(
                channels,
                Self::batch_template(contribution_options),
                true,
            );
            let one_by_one: Option<String> =
                match joint {
                    Ok(PChannelOutcome::Replayed(replay)) => {
                        walk_seconds = replay.walk_seconds;
                        guard_seconds = replay.guard_seconds;
                        if replay.results.iter().zip(&echoes).enumerate().any(
                            |(j, (result, echo))| {
                                result.channel != j || result.inputs_digest != *echo
                            },
                        ) {
                            Some("echo_mismatch".to_owned())
                        } else {
                            outcome = "joint".to_owned();
                            for (&rhs, result) in call.rhs.iter().zip(replay.results) {
                                entries.push((
                                    rhs,
                                    self.batch_entry_of(
                                        plan,
                                        rhs,
                                        Ok(result.reduction),
                                        PBatchRoute::Joint,
                                        None,
                                        call.id,
                                        options,
                                    ),
                                ));
                            }
                            None
                        }
                    }
                    Ok(PChannelOutcome::Declined { reason }) => Some(reason.code().to_owned()),
                    Err(error) => Some(error_kind(&error)),
                };
            if let Some(reason) = one_by_one {
                outcome = format!("one_by_one:{reason}");
                for &rhs in &call.rhs {
                    entries.push((
                        rhs,
                        self.batch_entry_of(
                            plan,
                            rhs,
                            alone(rhs),
                            PBatchRoute::OneByOne,
                            Some(reason.clone()),
                            call.id,
                            options,
                        ),
                    ));
                }
            }
        }
        let stats = PBatchStatsCall {
            id: call.id,
            loops: call.loops,
            rhs: call.rhs.len() as u64,
            union_keys: call.union_keys as u64,
            input_pairs: call.input_pairs as u64,
            outcome,
            seconds: started.elapsed().as_secs_f64(),
            cpu_seconds: 0.0,
            anon_peak_bytes: 0,
            walk_seconds,
            guard_seconds,
            outside: Vec::new(),
            split: false,
        };
        (entries, stats)
    }

    /// Runs the plan's calls (all, or the ids in `only`) into the spool, then writes the outcomes of every
    /// contribution whose right-hand sides all have their end. A deterministic failure of an RHS alone is kept in the
    /// spool (`.e`); a resource failure is not (a retry with more memory may pass).
    pub fn batch_run(
        &self,
        plan: &PBatchPlan,
        only: Option<&BTreeSet<u64>>,
        options: &PBatchRunOptions,
    ) -> Result<PBatchRunReport, PError> {
        let mut report = PBatchRunReport::default();
        let mut resource: BTreeMap<usize, PBatchError> = BTreeMap::new();
        for call in &plan.calls {
            if only.is_some_and(|ids| !ids.contains(&call.id)) {
                continue;
            }
            let (entries, stats) = self.batch_call(plan, call, options);
            for (rhs, entry) in entries {
                let directory = spool(options, plan.rhs[rhs].loops);
                std::fs::create_dir_all(&directory)
                    .map_err(|error| refused(format!("{}: {error}", directory.display())))?;
                match entry {
                    Entry::Done {
                        result,
                        route,
                        reason,
                        call: id,
                    } => self.batch_write_spool(
                        &directory,
                        &result,
                        route,
                        reason.as_deref(),
                        id,
                        options,
                    )?,
                    Entry::Failed(error) if error.reason == PBatchErrorReason::Deterministic => {
                        write_failure(&directory, &plan.rhs[rhs].rhs_digest, &error)?;
                    }
                    Entry::Failed(error) => {
                        resource.insert(rhs, error);
                    }
                }
            }
            report.calls.push(stats);
        }
        // Outcomes.
        for (index, contribution) in plan.contributions.iter().enumerate() {
            let Some(outcome) = next_outcome(&plan.directories[index])? else {
                continue; // a result exists already
            };
            let mut rhs_results = Vec::with_capacity(contribution.rhs.len());
            let mut stats_rhs = Vec::with_capacity(contribution.rhs.len());
            let mut failure: Option<PBatchError> = None;
            let mut waiting = false;
            for (position, rhs) in contribution.rhs.iter().enumerate() {
                let at = plan
                    .rhs
                    .iter()
                    .position(|r| r.holders.contains(&(index, position)))
                    .ok_or_else(|| refused("a right-hand side outside the plan"))?;
                let digest = &plan.rhs[at].rhs_digest;
                let directory = spool(options, plan.rhs[at].loops);
                if let Some(error) = resource.get(&at) {
                    failure.get_or_insert_with(|| error.clone());
                    continue;
                }
                if let Some(error) = read_failure(&directory, digest)? {
                    failure.get_or_insert(error);
                    continue;
                }
                match self.batch_read_spool(&directory, digest, options)? {
                    Some((mut result, route, reason, call)) => {
                        result.tag = rhs.tag.clone();
                        // The call's figures when it ran in this job (a spool hit of another job: 0).
                        let ran = report.calls.iter().find(|c| c.id == call);
                        stats_rhs.push(PBatchStatsRhs {
                            tag: rhs.tag.clone(),
                            rhs_digest: digest.clone(),
                            route,
                            reason,
                            call,
                            members: ran.map_or(0, |c| c.rhs),
                            union_keys: ran.map_or(0, |c| c.union_keys),
                            share: ran.map_or(1.0, |c| {
                                plan.rhs[at].inputs as f64 / (c.input_pairs.max(1) as f64)
                            }),
                        });
                        rhs_results.push(result);
                    }
                    None => waiting = true,
                }
            }
            if failure.is_none() && waiting {
                report.waiting.push(index);
                continue;
            }
            std::fs::create_dir_all(&outcome)
                .map_err(|error| refused(format!("{}: {error}", outcome.display())))?;
            batch_write_stats(
                &outcome,
                &PBatchStats {
                    schema: P_BATCH_STATS_SCHEMA.to_owned(),
                    pool: plan.pool_digest.clone(),
                    runner: options.runner.clone(),
                    runner_sha256: options.runner_sha256.clone(),
                    rhs: stats_rhs,
                    calls: report.calls.clone(),
                },
            )?;
            match failure {
                Some(mut error) => {
                    error.contribution = plan.digests[index].clone();
                    batch_write_error(&outcome, &error)?;
                    report.refused.push(index);
                }
                None => {
                    self.batch_write_result(
                        &PBatchResult {
                            contribution: plan.digests[index].clone(),
                            runner: options.runner.clone(),
                            runner_sha256: options.runner_sha256.clone(),
                            rhs: rhs_results,
                        },
                        &outcome,
                    )?;
                    report.results.push(index);
                }
            }
        }
        Ok(report)
    }
}

/// The outcome directory a new end of the contribution goes to: `None` when an outcome holds a `result.rpb`
/// already, or the highest outcome holds a deterministic refusal (a rerun would only repeat it); else the highest
/// `outcome-<k>` when it holds neither file, or `outcome-<k+1>` (a retry after a resource refusal).
fn next_outcome(package: &Path) -> Result<Option<PathBuf>, PError> {
    let mut highest = 0u64;
    let entries = std::fs::read_dir(package)
        .map_err(|error| refused(format!("{}: {error}", package.display())))?;
    for entry in entries {
        let entry = entry.map_err(|error| refused(format!("{}: {error}", package.display())))?;
        let name = entry.file_name();
        let Some(k) = name
            .to_str()
            .and_then(|n| n.strip_prefix("outcome-"))
            .and_then(|k| k.parse::<u64>().ok())
        else {
            continue;
        };
        if entry.path().join(RESULT_FILE).exists() {
            return Ok(None);
        }
        highest = highest.max(k);
    }
    if highest > 0 {
        let last = package.join(format!("outcome-{highest}"));
        let error = last.join(ERROR_FILE);
        if error.exists() {
            if super::batch::batch_read_error(&error)?.reason == PBatchErrorReason::Deterministic {
                return Ok(None);
            }
        } else if !last.join(RESULT_FILE).exists() {
            return Ok(Some(last));
        }
    }
    Ok(Some(package.join(format!("outcome-{}", highest + 1))))
}

fn write_failure(directory: &Path, digest: &str, error: &PBatchError) -> Result<(), PError> {
    let path = directory.join(format!("{digest}.e"));
    if path.exists() {
        return Ok(());
    }
    let text =
        serde_json::to_string_pretty(error).map_err(|e| refused(format!("json: {e}")))? + "\n";
    let temporary = directory.join(format!("{digest}.e.tmp"));
    std::fs::write(&temporary, text)
        .map_err(|e| refused(format!("{}: {e}", temporary.display())))?;
    // Another job may have written the same entry meanwhile: then that one stays.
    let linked = std::fs::hard_link(&temporary, &path);
    let _ = std::fs::remove_file(&temporary);
    match linked {
        Err(e) if !path.exists() => Err(refused(format!("{}: {e}", path.display()))),
        _ => Ok(()),
    }
}

fn read_failure(directory: &Path, digest: &str) -> Result<Option<PBatchError>, PError> {
    let path = directory.join(format!("{digest}.e"));
    if !path.exists() {
        return Ok(None);
    }
    let text =
        std::fs::read_to_string(&path).map_err(|e| refused(format!("{}: {e}", path.display())))?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| refused(format!("{}: {e}", path.display())))
}
