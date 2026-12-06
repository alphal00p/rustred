//! pbatch1 B3 / B4: the route (B) runner (WS/notes/pbatch1/FORMAT.md §1, §8): a plan of joint calls over the
//! right-hand sides of a pool's contributions, fixed by the pool, the options and the binary (not by the spool); a
//! spool of finished right-hand sides, content-addressed by `rhs_digest` and bound to the runner binary (resume, and an
//! identical RHS reduced once); the calls, each ONE `try_reduce_channels` (per-input guards) with a visible
//! one-by-one route after a decline or a failed joint call; and, in an assembling run only (no `--calls` subset), the
//! outcomes: per contribution a NEW `outcome-<k>/` (claimed by an exclusive mkdir, never reused) with `stats.json`
//! and then exactly one of `result.rpb` / `error.json`, written only when every right-hand side has its end.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::algebra::Coefficient;
use crate::family::IntegralKey;
use crate::reduction::{
    ModularCommon, OrderedSchedulerOptions, OrderedWeightArithmetic, PolynomialOptions,
    ReductionLimits, SampledOptions, take_resume_storage_stop,
};

use super::PresentationId;
use super::batch::{
    CONTRIBUTION_FILE, ERROR_FILE, P_BATCH_ERROR_SCHEMA, P_BATCH_STATS_SCHEMA, PBatchArithmetic,
    PBatchContribution, PBatchError, PBatchErrorReason, PBatchErrorRhs, PBatchOptions, PBatchPool,
    PBatchResult, PBatchRhsResult, PBatchRoute, PBatchStats, PBatchStatsCall, PBatchStatsRhs,
    RESULT_FILE, batch_read_error, batch_write_error, batch_write_stats, read_json,
    write_json_once,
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

/// The schedule and identity of a run: never changes a result's bytes (except the runner identity it binds).
#[derive(Clone, Debug, PartialEq)]
pub struct PBatchRunOptions {
    /// Right-hand sides per joint call (K cap, default 16).
    pub max_rhs: usize,
    /// Union keys per joint call (`None`: no cap); an RHS above it alone is a call of its own.
    pub max_keys: Option<usize>,
    pub mode: PBatchMode,
    /// The runner's identity: the full 40-hex commit it was built from and the sha256 of its binary file (F8).
    pub runner: String,
    pub runner_sha256: String,
    /// The spool root (`pool.json`'s `work` unless overridden).
    pub work: PathBuf,
    /// Echoed verbatim in error.json (`run --node-class`, F5; e.g. itphlies-64) and the run's memory bound
    /// (`run --memory-gb`).
    pub node_class: Option<String>,
    pub memory_gb: Option<f64>,
    /// Batch 5 (fit-first): the key cap of a forced split (`run --chunk-keys N`), echoed in error.json beside the bound.
    pub chunk_keys: Option<usize>,
}

/// One distinct right-hand side of a plan and the contributions that hold it.
#[derive(Clone, Debug, PartialEq)]
pub struct PBatchPlanRhs {
    pub rhs_digest: String,
    pub loops: u8,
    /// Its presentations (of its inputs), sorted.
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

/// A pool's plan: its contributions (read and verified), the distinct right-hand sides and the calls over ALL of
/// them (call ids do not depend on the spool, F3).
pub struct PBatchPlan {
    pub pool_digest: String,
    pub directories: Vec<PathBuf>,
    pub contributions: Vec<PBatchContribution>,
    pub digests: Vec<String>,
    pub rhs: Vec<PBatchPlanRhs>,
    pub calls: Vec<PBatchPlanCall>,
}

/// What a run did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PBatchRunReport {
    /// Contributions that got a `result.rpb` / an `error.json` in this (assembling) run, and those whose right-hand
    /// sides do not all have their end yet.
    pub results: Vec<usize>,
    pub refused: Vec<usize>,
    pub waiting: Vec<usize>,
    /// The calls this run reduced (calls whose right-hand sides were all in the spool are not run).
    pub calls: Vec<PBatchStatsCall>,
    /// Right-hand sides stopped by a resource limit in this run (no spool entry: a rerun reduces them again).
    pub resource_stops: usize,
}

/// A right-hand side's end: its result and route, or its own failure.
enum Entry {
    Done {
        result: PBatchRhsResult,
        route: PBatchRoute,
        reason: Option<String>,
        call: u64,
    },
    Failed(PBatchError),
}

/// The spool directory of a level and runner binary (F10).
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

/// Review N14 / R4-N1: the process's RUSTRED_* variables, read once at the start of a run; a name or value that is
/// not UTF-8 is left out (std::env::vars() panics on it). The Symbolica licence is not a RUSTRED_* variable.
fn rustred_environment() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, _)| name.starts_with("RUSTRED_"))
        .collect()
}

/// Review B2: after a reduction of `call`, the storage stop the engine marked for it (cleared) as the call's `Err`
/// when the reduction failed: its error is not a result of the right-hand side (F§5: "NOT an error.json ... a storage
/// stop"). A stop marked under a reduction that succeeded is dropped with the next clear.
fn storage_stop_of<T>(call: &PBatchPlanCall, reduction: &Result<T, PError>) -> Result<(), PError> {
    if reduction.is_err()
        && let Some(stop) = take_resume_storage_stop()
    {
        return Err(refused(format!("call {}: storage stop: {stop}", call.id)));
    }
    Ok(())
}

/// `resource` for every refusal of resources ([`PError::is_resource`]: budget and memory stops, a Symbolica resource
/// limit anywhere in the causes, chunk1's `ChunkOverBound`; F§5), `deterministic` for every other refusal.
pub fn batch_error_reason(error: &PError) -> PBatchErrorReason {
    if error.is_resource() {
        PBatchErrorReason::Resource
    } else {
        PBatchErrorReason::Deterministic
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

fn has_entry(options: &PBatchRunOptions, rhs: &PBatchPlanRhs) -> bool {
    let directory = spool(options, rhs.loops);
    directory.join(format!("{}.r", rhs.rhs_digest)).exists()
        || directory.join(format!("{}.e", rhs.rhs_digest)).exists()
}

impl PLibrary {
    /// The plan of a pool: reads every contribution (`<directory>/contribution.rpb`, a relative directory taken from
    /// `root`, the directory of pool.json; F6), checks its digest against the pool's and its loop count against the
    /// pool's `level` (F4), dedupes the right-hand sides by `rhs_digest`, and cuts ALL of them into calls (ids fixed
    /// by the pool, the options and the binary; the spool decides only what a run still reduces, F3).
    pub fn batch_plan(
        &self,
        pool: &PBatchPool,
        root: &Path,
        options: &PBatchRunOptions,
    ) -> Result<PBatchPlan, PError> {
        self.batch_plan_with_arities(pool, root, options, crate::compiled_runtime_arities())
    }

    /// [`Self::batch_plan`] for a binary that has the owner arities `compiled` (tests name a smaller list). Review N2:
    /// a library with Custom owners of an arity outside `compiled` is refused before anything is reduced or written
    /// (a refusal of the binary, exit 6; never a deterministic refusal of a right-hand side, which would be final).
    /// Review N15a: the pool's `content_digest` must be the library's.
    #[doc(hidden)]
    pub fn batch_plan_with_arities(
        &self,
        pool: &PBatchPool,
        root: &Path,
        options: &PBatchRunOptions,
        compiled: &[usize],
    ) -> Result<PBatchPlan, PError> {
        // Batch 5 PB-1 (X.L9, R4-N14, D-Nb): the engine switches and RUSTRED_P_CHUNK_* are checked here, for every
        // caller (F2 lived in the CLI only): a malformed one is a refusal of the run before anything is read or
        // written, never a deterministic `.e` for every right-hand side.
        crate::reduction::ModularCommon::check_replay_environment()
            .map_err(|error| refusal(format!("a malformed engine switch: {error}")))?;
        self.chunking_setting()
            .map_err(|error| refusal(format!("a malformed RUSTRED_P_CHUNK_* setting: {error}")))?;
        if pool.library.identity != self.identity() {
            return Err(refused("the pool names another library"));
        }
        let missing = self.uncompiled_owner_arities(compiled);
        if !missing.is_empty() {
            return Err(refusal(format!(
                "this binary lacks the owner arities {missing:?} of the library's Custom programs (compiled: \
                 {compiled:?}; rebuild with RUSTRED_RUNTIME_ARITIES including them); nothing was run or written"
            )));
        }
        let content = self.batch_content()?;
        if pool.library.content_digest != content {
            return Err(refused(format!(
                "the pool names library content {}, the library is {content}",
                pool.library.content_digest
            )));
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
            if contribution.options.loops != pool.level {
                return Err(refused(format!(
                    "{}: a contribution of {} loops in a pool of level {}",
                    directory.display(),
                    contribution.options.loops,
                    pool.level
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
        // Every right-hand side, grouped and ordered deterministically. Review B3: the options line is part of the
        // group (a call reduces all its right-hand sides with ONE template, so it never mixes options; every holder
        // of an RHS has its options, which its rhs_digest binds). In a pool of one options line the groups, their
        // order and so the call ids are those without it.
        let mut groups: BTreeMap<(u8, String, Vec<u32>, Option<usize>), Vec<usize>> =
            BTreeMap::new();
        for (index, rhs) in plan.rhs.iter().enumerate() {
            let holder = rhs.holders[0].0;
            let contribution = match options.mode {
                PBatchMode::Across => None,
                PBatchMode::Within => Some(holder),
            };
            let line = plan.contributions[holder].options.line();
            groups
                .entry((rhs.loops, line, rhs.presentations.clone(), contribution))
                .or_default()
                .push(index);
        }
        let max_rhs = options.max_rhs.max(1);
        let keys_of = |plan: &PBatchPlan, rhs: usize| -> BTreeSet<(u32, Vec<i64>)> {
            let (contribution, position) = plan.rhs[rhs].holders[0];
            plan.contributions[contribution].rhs[position]
                .inputs
                .iter()
                .map(|(p, key, _)| (p.0, key.powers().to_vec()))
                .collect()
        };
        for ((loops, _, _, _), mut members) in groups {
            members.sort_by(|&a, &b| {
                plan.rhs[b]
                    .inputs
                    .cmp(&plan.rhs[a].inputs)
                    .then_with(|| plan.rhs[a].rhs_digest.cmp(&plan.rhs[b].rhs_digest))
            });
            let mut current: Vec<usize> = Vec::new();
            let mut union: BTreeSet<(u32, Vec<i64>)> = BTreeSet::new();
            let flush = |plan: &mut PBatchPlan,
                         current: &mut Vec<usize>,
                         union: &mut BTreeSet<(u32, Vec<i64>)>| {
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
                current.push(member);
                union.extend(keys);
                if over_alone {
                    flush(&mut plan, &mut current, &mut union);
                }
            }
            flush(&mut plan, &mut current, &mut union);
        }
        Ok(plan)
    }

    /// The right-hand sides of a planned call without a spool entry (what a run still reduces).
    pub fn batch_pending(
        &self,
        plan: &PBatchPlan,
        call: &PBatchPlanCall,
        options: &PBatchRunOptions,
    ) -> Vec<usize> {
        call.rhs
            .iter()
            .copied()
            .filter(|&rhs| !has_entry(options, &plan.rhs[rhs]))
            .collect()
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
        let entry = &contribution.rhs[position];
        (&contribution.options, &entry.inputs, &entry.tag)
    }

    #[allow(clippy::too_many_arguments)]
    fn batch_entry_of(
        &self,
        plan: &PBatchPlan,
        rhs: usize,
        reduced: Result<PReduction, PError>,
        split: bool,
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
                    split,
                },
                route,
                reason,
                call,
            },
            Err(error) => {
                let (_, inputs, _) = Self::batch_rhs_inputs(plan, rhs);
                // The tag and contribution are set per contribution when its error.json is written (C6).
                Entry::Failed(PBatchError {
                    schema: P_BATCH_ERROR_SCHEMA.to_owned(),
                    contribution: String::new(),
                    reason: batch_error_reason(&error),
                    rhs: PBatchErrorRhs {
                        tag: String::new(),
                        rhs_digest: digest,
                    },
                    kind: error_kind(&error),
                    text: error.to_string(),
                    reproduce: self.request_context(inputs).reproduce,
                    bound_gib: options.memory_gb,
                    chunk_keys: options.chunk_keys,
                    node_class: options.node_class.clone(),
                    runner: options.runner.clone(),
                    runner_sha256: options.runner_sha256.clone(),
                })
            }
        }
    }

    /// One call over `rhs` (the call's right-hand sides still to reduce): ONE joint `try_reduce_channels` (K >= 2)
    /// or one `reduce` (K = 1); after a decline or a failed joint call each right-hand side alone (route
    /// one_by_one). Every right-hand side gets its end, except on a storage stop inside the call (review B2: a failed
    /// spill directory, file, write, sync or map, or any other stop the engine marks for batch callers,
    /// [`take_resume_storage_stop`]): then `Err` before anything of the call is written; the call stays pending and
    /// the run stops (exit 4, F§8).
    fn batch_call(
        &self,
        plan: &PBatchPlan,
        call: &PBatchPlanCall,
        rhs_list: &[usize],
        options: &PBatchRunOptions,
        environment: &BTreeMap<String, String>,
    ) -> Result<(Vec<(usize, Entry)>, PBatchStatsCall), PError> {
        let started = std::time::Instant::now();
        let cpu_started = process_cpu_seconds();
        let sampler = AnonSampler::start();
        // Batch 5 PB-7 (R4-N8): the largest anonymous memory of the call's chunks (chunk1's reports; forked chunks
        // included), which the sampler of THIS process does not see.
        let chunk_peak = std::cell::Cell::new(0u64);
        // Gate 2 part 3: whether a result is a sum of several chunks, and its cut, from chunk1's report of the call
        // just made (chunking off: never split).
        let chunked = |position: usize| -> (bool, Option<String>) {
            if self.chunking().is_none() {
                return (false, None);
            }
            super::chunking::last_report().map_or((false, None), |report| {
                chunk_peak.set(chunk_peak.get().max(report.anon_peak_bytes));
                (
                    report.is_split(position),
                    report.cut(position).map(str::to_owned),
                )
            })
        };
        let mut cuts: BTreeMap<String, String> = BTreeMap::new();
        #[allow(clippy::type_complexity)]
        let alone =
            |rhs: usize| -> Result<(Result<PReduction, PError>, (bool, Option<String>)), PError> {
                let (contribution_options, inputs, _) = Self::batch_rhs_inputs(plan, rhs);
                let _ = take_resume_storage_stop();
                let reduction = self.reduce(PReductionRequest {
                    inputs: inputs.to_vec(),
                    ..Self::batch_template(contribution_options)
                });
                storage_stop_of(call, &reduction)?;
                binary_refusal_of(call, &reduction)?;
                let split = chunked(0);
                Ok((reduction, split))
            };
        let mut entries = Vec::with_capacity(rhs_list.len());
        let mut outcome = String::from("alone");
        let (mut walk_seconds, mut guard_seconds) = (0.0, 0.0);
        if rhs_list.len() == 1 {
            let rhs = rhs_list[0];
            let (reduced, (split, cut)) = alone(rhs)?;
            if let Some(cut) = cut {
                cuts.insert(plan.rhs[rhs].rhs_digest.clone(), cut);
            }
            let entry = self.batch_entry_of(
                plan,
                rhs,
                reduced,
                split,
                PBatchRoute::Alone,
                None,
                call.id,
                options,
            );
            entries.push((rhs, entry));
        } else {
            let (contribution_options, ..) = Self::batch_rhs_inputs(plan, rhs_list[0]);
            // Review B3: the template is the first right-hand side's; the planner never puts two options lines in
            // one call, and a plan built otherwise is refused here before anything is reduced or written.
            if rhs_list
                .iter()
                .any(|&rhs| Self::batch_rhs_inputs(plan, rhs).0 != contribution_options)
            {
                return Err(refusal(format!(
                    "call {}: right-hand sides of different options in one call",
                    call.id
                )));
            }
            let channels: Vec<_> = rhs_list
                .iter()
                .map(|&rhs| Self::batch_rhs_inputs(plan, rhs).1.to_vec())
                .collect();
            let echoes: Vec<_> = channels
                .iter()
                .map(|inputs| p_inputs_digest(inputs))
                .collect();
            let _ = take_resume_storage_stop();
            let joint = self.try_reduce_channels(
                channels,
                Self::batch_template(contribution_options),
                true,
            );
            storage_stop_of(call, &joint)?;
            binary_refusal_of(call, &joint)?;
            let joint_split: Vec<(bool, Option<String>)> =
                (0..rhs_list.len()).map(&chunked).collect();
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
                            for ((&rhs, result), (split, cut)) in
                                rhs_list.iter().zip(replay.results).zip(joint_split)
                            {
                                if let Some(cut) = cut {
                                    cuts.insert(plan.rhs[rhs].rhs_digest.clone(), cut);
                                }
                                let entry = self.batch_entry_of(
                                    plan,
                                    rhs,
                                    Ok(result.reduction),
                                    split,
                                    PBatchRoute::Joint,
                                    None,
                                    call.id,
                                    options,
                                );
                                entries.push((rhs, entry));
                            }
                            None
                        }
                    }
                    Ok(PChannelOutcome::Declined { reason }) => Some(reason.code().to_owned()),
                    Err(error) => Some(error_kind(&error)),
                };
            if let Some(reason) = one_by_one {
                outcome = format!("one_by_one:{reason}");
                for &rhs in rhs_list {
                    let (reduced, (split, cut)) = alone(rhs)?;
                    if let Some(cut) = cut {
                        cuts.insert(plan.rhs[rhs].rhs_digest.clone(), cut);
                    }
                    let entry = self.batch_entry_of(
                        plan,
                        rhs,
                        reduced,
                        split,
                        PBatchRoute::OneByOne,
                        Some(reason.clone()),
                        call.id,
                        options,
                    );
                    entries.push((rhs, entry));
                }
            }
        }
        let mut outside = BTreeSet::new();
        for (_, entry) in &entries {
            if let Entry::Done { result, .. } = entry {
                outside.extend(result.outside.iter().map(|key| {
                    let powers: Vec<String> = key.powers.iter().map(i64::to_string).collect();
                    format!("{} p{}:{}", key.node, key.presentation.0, powers.join(","))
                }));
            }
        }
        let stats = PBatchStatsCall {
            id: call.id,
            loops: call.loops,
            rhs: rhs_list.len() as u64,
            union_keys: call.union_keys as u64,
            input_pairs: rhs_list.iter().map(|&r| plan.rhs[r].inputs as u64).sum(),
            outcome,
            seconds: started.elapsed().as_secs_f64(),
            cpu_seconds: (process_cpu_seconds() - cpu_started).max(0.0),
            anon_peak_bytes: sampler.finish().max(chunk_peak.get()),
            walk_seconds,
            guard_seconds,
            outside: outside.into_iter().collect(),
            split: !cuts.is_empty(),
            cuts,
            // Review N14: the switches this call ran under (read once at the start of the run; R4-N1).
            environment: environment.clone(),
        };
        Ok((entries, stats))
    }

    /// Runs the plan's calls (all, or the ids in `only`) on their right-hand sides without a spool entry, into the
    /// spool. A deterministic failure of an RHS alone is kept in the spool (`.e`); a resource failure is not (a
    /// retry with more memory may pass), it refuses its contributions in THIS run's outcomes only. With `only`
    /// (`run --calls`) nothing else is written (F2); without it, the run assembles: every contribution without a
    /// result.rpb and without a deterministic error.json in its highest outcome, whose right-hand sides all have their
    /// end, gets a new `outcome-<k>/` (F1).
    ///
    /// Gate 2 part 3: with chunk1's chunking on for this library ([`Self::chunking`]; `rustred p-batch run
    /// --memory-gb B` sets it, guards Sorted), every call is memory-bounded; a result summed from several chunks is
    /// written with `split=1` and its cut (stats.json), the others are the unsplit call's bytes.
    pub fn batch_run(
        &self,
        plan: &PBatchPlan,
        only: Option<&BTreeSet<u64>>,
        options: &PBatchRunOptions,
    ) -> Result<PBatchRunReport, PError> {
        // Batch 5 PB-1: a split result is written with Sorted guards only (FORMAT, gate 2 part 3): chunking from the
        // environment (ChunkOrder guards by default) would write split=1 results whose guards depend on the plan.
        // `rustred p-batch` sets None or Sorted itself; any other setting is a refusal of the run.
        match self
            .chunking_setting()
            .map_err(|error| refusal(format!("a malformed RUSTRED_P_CHUNK_* setting: {error}")))?
        {
            None => {}
            Some(chunking) if chunking.guards == super::chunking::PChunkGuards::Sorted => {}
            Some(chunking) => {
                return Err(refusal(format!(
                    "route (B) writes chunked results with Sorted guards only; this library's chunking has {:?} \
                     guards (set it with set_chunking, or run without RUSTRED_P_CHUNK_*); nothing was run or written",
                    chunking.guards
                )));
            }
        }
        // FORMAT copy c §8: a `.r` and a `.e` for one right-hand side is an integrity stop, before anything is written.
        if let Some(digest) = batch_spool_conflicts(plan, options).first() {
            return Err(integrity(format!(
                "the spool holds both {digest}.r and {digest}.e"
            )));
        }
        let environment = rustred_environment();
        let mut report = PBatchRunReport::default();
        let mut resource: BTreeMap<usize, PBatchError> = BTreeMap::new();
        for call in &plan.calls {
            if only.is_some_and(|ids| !ids.contains(&call.id)) {
                continue;
            }
            let pending = self.batch_pending(plan, call, options);
            if pending.is_empty() {
                continue;
            }
            // A storage stop inside the call: nothing of it is written, the run stops (review B2).
            let (entries, stats) = self.batch_call(plan, call, &pending, options, &environment)?;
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
                    } => {
                        let linked = self.batch_write_spool(
                            &directory,
                            &result,
                            route,
                            reason.as_deref(),
                            id,
                            options,
                        )?;
                        // Gate 2 part 2: the call's figures beside its spool entry, for the assembling run; only by the
                        // process that linked the entry (review R4-N3: else another process's figures name it).
                        if linked {
                            let sidecar = directory.join(format!("{}.s", plan.rhs[rhs].rhs_digest));
                            match write_json_once(&sidecar, &stats) {
                                Err(_) if sidecar.exists() => {}
                                other => other?,
                            }
                        }
                    }
                    Entry::Failed(error) if error.reason == PBatchErrorReason::Deterministic => {
                        batch_write_spool_failure(&directory, &plan.rhs[rhs].rhs_digest, &error)?;
                    }
                    Entry::Failed(error) => {
                        resource.insert(rhs, error);
                        report.resource_stops += 1;
                    }
                }
            }
            report.calls.push(stats);
        }
        if only.is_some() {
            return Ok(report);
        }
        // Outcomes (an assembling run).
        let holder_of: BTreeMap<(usize, usize), usize> = plan
            .rhs
            .iter()
            .enumerate()
            .flat_map(|(at, rhs)| rhs.holders.iter().map(move |&holder| (holder, at)))
            .collect();
        for (index, contribution) in plan.contributions.iter().enumerate() {
            if !needs_outcome(&plan.directories[index])? {
                continue;
            }
            let mut rhs_results = Vec::with_capacity(contribution.rhs.len());
            let mut stats_rhs = Vec::with_capacity(contribution.rhs.len());
            let mut own_calls: Vec<PBatchStatsCall> = Vec::new();
            let mut failure: Option<PBatchError> = None;
            let mut waiting = false;
            for (position, rhs) in contribution.rhs.iter().enumerate() {
                let at = holder_of[&(index, position)];
                let digest = &plan.rhs[at].rhs_digest;
                let directory = spool(options, plan.rhs[at].loops);
                let own = |mut error: PBatchError| {
                    // The refusal names THIS contribution and its own tag (C6, F9).
                    error.contribution = plan.digests[index].clone();
                    error.rhs.tag = rhs.tag.clone();
                    error
                };
                if let Some(error) = resource.get(&at) {
                    failure.get_or_insert_with(|| own(error.clone()));
                    continue;
                }
                if directory.join(format!("{digest}.r")).exists()
                    && directory.join(format!("{digest}.e")).exists()
                {
                    return Err(integrity(format!(
                        "the spool holds both {digest}.r and {digest}.e"
                    )));
                }
                if let Some(error) = read_failure(&directory, digest, options)? {
                    failure.get_or_insert_with(|| own(error));
                    continue;
                }
                match self.batch_read_spool(&directory, digest, options)? {
                    Some((mut result, route, reason, call)) => {
                        result.tag = rhs.tag.clone();
                        // The figures of the call that produced THIS entry: its sidecar `.s` only (written by that
                        // call's process, this run's or an earlier one; absent: unknown, 0). Never this run's figures
                        // of a call with the same id: a rerun of a call reduces only its RHS without an entry.
                        let ran = read_call_stats(&directory, digest);
                        if let Some(figures) = &ran
                            && !own_calls.contains(figures)
                        {
                            own_calls.push(figures.clone());
                        }
                        let ran = ran.as_ref();
                        stats_rhs.push(PBatchStatsRhs {
                            tag: rhs.tag.clone(),
                            rhs_digest: digest.clone(),
                            input_pairs: rhs.inputs.len() as u64,
                            route,
                            reason,
                            call,
                            members: ran.map_or(0, |c| c.rhs),
                            union_keys: ran.map_or(0, |c| c.union_keys),
                            share: ran.map_or(1.0, |c| {
                                rhs.inputs.len() as f64 / (c.input_pairs.max(1) as f64)
                            }),
                            cut: ran.and_then(|c| c.cuts.get(digest.as_str()).cloned()),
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
            let calls: Vec<PBatchStatsCall> = own_calls;
            let outcome = claim_outcome(&plan.directories[index])?;
            batch_write_stats(
                &outcome,
                &PBatchStats {
                    schema: P_BATCH_STATS_SCHEMA.to_owned(),
                    pool: plan.pool_digest.clone(),
                    runner: options.runner.clone(),
                    runner_sha256: options.runner_sha256.clone(),
                    rhs: stats_rhs,
                    calls,
                },
            )?;
            match failure {
                Some(error) => {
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

/// The k of an outcome directory name: `outcome-<k>`, k written in decimal without a sign or a leading zero.
/// `Some(Err(..))` for a name that reads as a number but not in that form (`outcome-+1`, `outcome-01`): two such names
/// could stand for one outcome (batch 5 PB-11, R-N8). `None` for every other name (`*.tmp.*` files included).
pub fn batch_outcome_index(name: &str) -> Option<Result<u64, String>> {
    let digits = name.strip_prefix("outcome-")?;
    let unsigned = digits.strip_prefix('+').unwrap_or(digits);
    if unsigned.is_empty() || !unsigned.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(match digits.parse::<u64>() {
        Ok(k) if k.to_string() == digits => Ok(k),
        _ => Err(format!(
            "{name}: an outcome directory must be named outcome-<k> with k in plain decimal"
        )),
    })
}

/// The `outcome-<k>` directories of a package, by k. A directory named like an outcome but not in the canonical form
/// ([`batch_outcome_index`]) is an integrity stop.
pub fn batch_outcomes(package: &Path) -> Result<BTreeMap<u64, PathBuf>, PError> {
    let mut out = BTreeMap::new();
    let entries = std::fs::read_dir(package)
        .map_err(|error| refused(format!("{}: {error}", package.display())))?;
    for entry in entries {
        let entry = entry.map_err(|error| refused(format!("{}: {error}", package.display())))?;
        let name = entry.file_name();
        match name.to_str().and_then(batch_outcome_index) {
            Some(Ok(k)) => {
                out.insert(k, entry.path());
            }
            Some(Err(problem)) => {
                return Err(integrity(format!("{}: {problem}", package.display())));
            }
            None => {}
        }
    }
    Ok(out)
}

fn outcomes(package: &Path) -> Result<BTreeMap<u64, PathBuf>, PError> {
    batch_outcomes(package)
}

/// F1: a contribution gets a new outcome unless an outcome holds a result.rpb or its highest outcome holds a
/// deterministic error.json (empty, absent or resource-refused highest outcomes are retried).
fn needs_outcome(package: &Path) -> Result<bool, PError> {
    let outcomes = outcomes(package)?;
    if outcomes.values().any(|o| o.join(RESULT_FILE).exists()) {
        return Ok(false);
    }
    if let Some(highest) = outcomes.values().next_back() {
        let error = highest.join(ERROR_FILE);
        if error.exists() && batch_read_error(&error)?.reason == PBatchErrorReason::Deterministic {
            return Ok(false);
        }
    }
    Ok(true)
}

/// C1: a NEW outcome directory above every existing one, claimed by an exclusive mkdir (never reused: an outcome
/// left with stats.json alone by a stopped writer stays EMPTY).
fn claim_outcome(package: &Path) -> Result<PathBuf, PError> {
    // Batch 5 PB-11: k + 1 is checked (an outcome-18446744073709551615 would overflow it).
    let next = |k: u64| {
        k.checked_add(1)
            .ok_or_else(|| integrity(format!("{}: no outcome index above {k}", package.display())))
    };
    let mut k = next(outcomes(package)?.keys().next_back().copied().unwrap_or(0))?;
    loop {
        let directory = package.join(format!("outcome-{k}"));
        match std::fs::create_dir(&directory) {
            Ok(()) => return Ok(directory),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => k = next(k)?,
            Err(error) => return Err(refused(format!("{}: {error}", directory.display()))),
        }
    }
}

/// The prefix of the runner's INTEGRITY stops (FORMAT copy c §8 "Spool scope"): `rustred p-batch` exits 6 on them,
/// nothing is written; every other `Err` of [`PLibrary::batch_run`] is a storage stop (exit 4).
pub const P_BATCH_INTEGRITY: &str = "p-batch: integrity: ";

fn integrity(detail: impl Into<String>) -> PError {
    PError::Unsupported(format!("{P_BATCH_INTEGRITY}{}", detail.into()))
}

/// Whether an error of the runner is an integrity stop (exit 6), not a storage stop (exit 4).
pub fn batch_is_integrity_stop(error: &PError) -> bool {
    matches!(error, PError::Unsupported(text) if text.starts_with(P_BATCH_INTEGRITY))
}

/// The prefix of the runner's REFUSALS of the run as a whole (review N2 and D-Nd): a binary that lacks an owner arity
/// the library needs, chunking switched on before gate 2 wires it, a call that mixes options lines. `rustred p-batch`
/// exits 6 on them; nothing of the refused call is written, and no right-hand side is ever refused for them.
pub const P_BATCH_REFUSED: &str = "p-batch: refused: ";

fn refusal(detail: impl Into<String>) -> PError {
    PError::Unsupported(format!("{P_BATCH_REFUSED}{}", detail.into()))
}

/// Whether an error of the runner is a refusal of the run (exit 6), not a storage stop (exit 4).
pub fn batch_is_refusal_stop(error: &PError) -> bool {
    matches!(error, PError::Unsupported(text) if text.starts_with(P_BATCH_REFUSED))
}

/// Review N2 backstop: a reduction refused because this binary lacks an arity is a refusal of the binary (exit 6),
/// never a deterministic refusal of the right-hand side (that would be final for its packages).
fn binary_refusal_of<T>(
    call: &PBatchPlanCall,
    reduction: &Result<T, PError>,
) -> Result<(), PError> {
    if let Err(error) = reduction {
        let text = error.to_string();
        if text.contains("is not compiled into this RustRed") {
            return Err(refusal(format!("call {}: {text}", call.id)));
        }
    }
    Ok(())
}

/// Gate 2 part 2: the figures of the call that produced `<digest>.r`, written by that call's process beside it as
/// `<digest>.s` (stats.json's call object; never digested, written once, optional: absent or unreadable = unknown).
fn read_call_stats(directory: &Path, digest: &str) -> Option<PBatchStatsCall> {
    let path = directory.join(format!("{digest}.s"));
    path.exists()
        .then(|| read_json::<PBatchStatsCall>(&path).ok())
        .flatten()
}

/// Two refusals of one right-hand side are ONE refusal when equal apart from `reproduce`, `bound_gib`, `chunk_keys` and
/// `node_class` (the run's resources and where it ran, not the refusal).
fn same_refusal(a: &PBatchError, b: &PBatchError) -> bool {
    let core = |e: &PBatchError| PBatchError {
        reproduce: String::new(),
        bound_gib: None,
        chunk_keys: None,
        node_class: None,
        ..e.clone()
    };
    core(a) == core(b)
}

/// Gate 2 (FORMAT copy c §8, review N1): the deterministic failure of an RHS alone, `<directory>/<digest>.e`, written
/// once (exclusive temporary, fsync, link). When an entry is there already (another job's), it stays: ONE refusal if
/// equal apart from `reproduce`, `bound_gib`, `chunk_keys` and `node_class`; otherwise an integrity stop (a deterministic refusal
/// that changes is not deterministic). The runner itself writes a `.e` only for an RHS without a spool entry.
#[doc(hidden)]
pub fn batch_write_spool_failure(
    directory: &Path,
    digest: &str,
    error: &PBatchError,
) -> Result<(), PError> {
    let path = directory.join(format!("{digest}.e"));
    if !path.exists() {
        match write_json_once(&path, error) {
            Ok(()) => return Ok(()),
            Err(_) if path.exists() => {}
            Err(other) => return Err(other),
        }
    }
    let kept = read_json::<PBatchError>(&path)?;
    if same_refusal(&kept, error) {
        Ok(())
    } else {
        Err(integrity(format!(
            "{}: a second refusal of the same right-hand side differs ({}: {} / {}: {})",
            path.display(),
            kept.kind,
            kept.text,
            error.kind,
            error.text
        )))
    }
}

/// `<directory>/<digest>.e`, checked (review N1): this schema, this right-hand side, deterministic, without a
/// contribution or tag (empty strings), written by this runner binary; else an integrity stop.
fn read_failure(
    directory: &Path,
    digest: &str,
    options: &PBatchRunOptions,
) -> Result<Option<PBatchError>, PError> {
    let path = directory.join(format!("{digest}.e"));
    if !path.exists() {
        return Ok(None);
    }
    let error = read_json::<PBatchError>(&path)?;
    if error.schema != P_BATCH_ERROR_SCHEMA
        || error.rhs.rhs_digest != digest
        || error.reason != PBatchErrorReason::Deterministic
        || !error.contribution.is_empty()
        || !error.rhs.tag.is_empty()
        || error.runner_sha256 != options.runner_sha256
    {
        return Err(integrity(format!(
            "{}: not this spool's refusal of {digest}",
            path.display()
        )));
    }
    Ok(Some(error))
}

/// FORMAT copy c §8: the right-hand sides of `plan` whose spool holds both a `.r` and a `.e` (an integrity stop).
pub fn batch_spool_conflicts(plan: &PBatchPlan, options: &PBatchRunOptions) -> Vec<String> {
    plan.rhs
        .iter()
        .filter(|rhs| {
            let directory = spool(options, rhs.loops);
            directory.join(format!("{}.r", rhs.rhs_digest)).exists()
                && directory.join(format!("{}.e", rhs.rhs_digest)).exists()
        })
        .map(|rhs| rhs.rhs_digest.clone())
        .collect()
}

/// The process's user + system CPU seconds (0 where unknown).
fn process_cpu_seconds() -> f64 {
    #[cfg(unix)]
    {
        // SAFETY: getrusage writes the struct it is given.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // Gate 2 part 3: the process and its reaped children (chunk1 runs chunks in forked children).
        let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 * 1e-6;
        let mut total = 0.0;
        for who in [libc::RUSAGE_SELF, libc::RUSAGE_CHILDREN] {
            if unsafe { libc::getrusage(who, &mut usage) } == 0 {
                total += seconds(usage.ru_utime) + seconds(usage.ru_stime);
            }
        }
        total
    }
    #[cfg(not(unix))]
    {
        0.0
    }
}

/// The process's anonymous resident memory (`RssAnon` of /proc/self/status) in bytes (0 where unknown).
fn rss_anon_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("RssAnon:")?
                    .trim()
                    .strip_suffix("kB")?
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
        })
        .map_or(0, |kib| kib * 1024)
}

/// The peak of `RssAnon` during a call, sampled every 200 ms by a thread of its own.
struct AnonSampler {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    peak: std::sync::Arc<std::sync::atomic::AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AnonSampler {
    fn start() -> Self {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let peak = std::sync::Arc::new(AtomicU64::new(rss_anon_bytes()));
        let thread = {
            let (stop, peak) = (stop.clone(), peak.clone());
            std::thread::Builder::new()
                .name("p-batch-anon".to_owned())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        peak.fetch_max(rss_anon_bytes(), Ordering::Relaxed);
                    }
                })
                .ok()
        };
        Self { stop, peak, thread }
    }

    fn finish(mut self) -> u64 {
        use std::sync::atomic::Ordering;
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.peak.fetch_max(rss_anon_bytes(), Ordering::Relaxed);
        self.peak.load(Ordering::Relaxed)
    }
}

impl Drop for AnonSampler {
    /// A call left early (a storage stop) ends its sampling thread too.
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}
