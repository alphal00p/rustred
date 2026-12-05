//! `rustred p-batch plan | run | check` (owner: pbatch1, B5; WS/notes/pbatch1/FORMAT.md §8): the route (B) runner.
//!
//! ```text
//! rustred p-batch plan  <library dir> <pool.json> [--max-rhs K] [--max-keys N] [--mode across|within] [--work DIR]
//!     one JSON line per call of the plan (right-hand sides without a spool entry): id, loops, K, union keys, input
//!     pairs, rhs digests; then a summary line. Nothing is reduced or written.
//! rustred p-batch run   <library dir> <pool.json> [--calls ID,ID,...] [--max-rhs K] [--max-keys N]
//!                       [--mode across|within] [--work DIR] [--spill-dir DIR] [--memory-gb B] [--revision REV]
//!     reduces the planned calls (all, or the listed ids) into the spool, then writes the outcome of every
//!     contribution whose right-hand sides all have their end: outcome-<k>/ with stats.json and result.rpb or
//!     error.json. One core per call; run several jobs on disjoint --calls lists for parallelism.
//! rustred p-batch check <library dir> <package dir>
//!     re-verifies the package's highest outcome against its contribution (digests, echoes, terms digests).
//! ```
//! Exit codes: 0 every contribution of the pool has a result (run) / the outcome verifies (check); 3 some
//! contributions refused (their error.json written) / the outcome is an error.json; 4 a storage stop (nothing written
//! for the running call; rerun) or, for run, contributions still waiting for right-hand sides of other jobs' calls;
//! 6 the library or the pool was refused (no error.json anywhere). `--memory-gb` is recorded in v1 (the in-call
//! bound comes with chunk1); `--spill-dir` sets the trace spill directory of this process.
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustred::propagator::batch::{
    CONTRIBUTION_FILE, ERROR_FILE, RESULT_FILE, batch_read_error, batch_read_pool,
};
use rustred::propagator::batch_run::{PBatchMode, PBatchRunOptions};
use rustred::propagator::library::PLibrary;

use super::super::error::CliError;
use crate::propagator::{PLibraryOptions, PLibrarySource, load_p_library};

struct Arguments {
    action: String,
    library: PathBuf,
    target: PathBuf,
    calls: Option<BTreeSet<u64>>,
    max_rhs: usize,
    max_keys: Option<usize>,
    mode: PBatchMode,
    work: Option<PathBuf>,
    spill_dir: Option<PathBuf>,
    memory_gb: Option<f64>,
    revision: Option<String>,
}

fn usage(detail: impl Into<String>) -> CliError {
    CliError::Input(format!(
        "rustred p-batch: {} (usage: p-batch plan|run|check <library dir> <pool.json | package dir> [options])",
        detail.into()
    ))
}

fn parse(arguments: Vec<OsString>) -> Result<Arguments, CliError> {
    let mut words = arguments.into_iter().map(|word| {
        word.into_string()
            .map_err(|_| usage("an argument is not UTF-8"))
    });
    let mut next = |what: &str| -> Result<String, CliError> {
        words
            .next()
            .ok_or_else(|| usage(format!("missing {what}")))?
    };
    let action = next("the action")?;
    if !matches!(action.as_str(), "plan" | "run" | "check") {
        return Err(usage(format!("unknown action '{action}'")));
    }
    let library = PathBuf::from(next("the library directory")?);
    let target = PathBuf::from(next("the pool or package")?);
    let mut parsed = Arguments {
        action,
        library,
        target,
        calls: None,
        max_rhs: 16,
        max_keys: None,
        mode: PBatchMode::Across,
        work: None,
        spill_dir: None,
        memory_gb: None,
        revision: None,
    };
    while let Ok(flag) = next("an option") {
        let mut value = || next(&format!("the value of {flag}"));
        match flag.as_str() {
            "--calls" => {
                let list = value()?;
                parsed.calls = Some(
                    list.split(',')
                        .map(|id| id.parse().map_err(|_| usage(format!("--calls '{list}'"))))
                        .collect::<Result<_, _>>()?,
                );
            }
            "--max-rhs" => {
                parsed.max_rhs = value()?.parse().map_err(|_| usage("--max-rhs"))?;
            }
            "--max-keys" => {
                parsed.max_keys = Some(value()?.parse().map_err(|_| usage("--max-keys"))?);
            }
            "--mode" => {
                parsed.mode = match value()?.as_str() {
                    "across" => PBatchMode::Across,
                    "within" => PBatchMode::Within,
                    other => return Err(usage(format!("--mode '{other}'"))),
                };
            }
            "--work" => parsed.work = Some(PathBuf::from(value()?)),
            "--spill-dir" => parsed.spill_dir = Some(PathBuf::from(value()?)),
            "--memory-gb" => {
                parsed.memory_gb = Some(value()?.parse().map_err(|_| usage("--memory-gb"))?);
            }
            "--revision" => parsed.revision = Some(value()?),
            other => return Err(usage(format!("unknown option '{other}'"))),
        }
    }
    Ok(parsed)
}

fn load(directory: &Path) -> Arc<PLibrary> {
    // The descent certificate is the package's (checked when it was gated); the runner loads like a reduce job.
    match load_p_library(
        PLibrarySource::Directory(directory.to_path_buf()),
        &PLibraryOptions {
            verify_descent: false,
        },
    ) {
        Ok(library) => library,
        Err(error) => {
            eprintln!(
                "rustred p-batch: the package {} was refused at load: {error}",
                directory.display()
            );
            std::process::exit(6);
        }
    }
}

/// The sha256 of this binary (bound in every result and spool entry).
fn binary_sha256() -> Result<String, CliError> {
    let path = std::env::current_exe()
        .map_err(|error| CliError::Input(format!("rustred p-batch: own binary: {error}")))?;
    let bytes = std::fs::read(&path).map_err(|error| {
        CliError::Input(format!("rustred p-batch: {}: {error}", path.display()))
    })?;
    Ok(rustred::propagator::relation_entries::sha256_hex(&bytes))
}

pub(super) fn run(arguments: Vec<OsString>) -> Result<(), CliError> {
    let arguments = parse(arguments)?;
    if arguments.action == "check" {
        return check(&arguments);
    }
    let library = load(&arguments.library);
    let pool = match batch_read_pool(&arguments.target) {
        Ok(pool) => pool,
        Err(error) => {
            eprintln!("rustred p-batch: {error}");
            std::process::exit(6);
        }
    };
    let root = arguments
        .target
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let options = PBatchRunOptions {
        max_rhs: arguments.max_rhs,
        max_keys: arguments.max_keys,
        mode: arguments.mode,
        runner: arguments
            .revision
            .clone()
            .unwrap_or_else(|| format!("rustred-{}", env!("CARGO_PKG_VERSION"))),
        runner_sha256: binary_sha256()?,
        work: arguments
            .work
            .clone()
            .unwrap_or_else(|| PathBuf::from(&pool.work)),
    };
    let plan = match library.batch_plan(&pool, &root, &options) {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!("rustred p-batch: the pool was refused: {error}");
            std::process::exit(6);
        }
    };
    if arguments.action == "plan" {
        for call in &plan.calls {
            let digests: Vec<&str> = call
                .rhs
                .iter()
                .map(|&r| plan.rhs[r].rhs_digest.as_str())
                .collect();
            println!(
                "{}",
                serde_json::json!({"call": call.id, "loops": call.loops, "rhs": call.rhs.len(),
                    "union_keys": call.union_keys, "input_pairs": call.input_pairs, "rhs_digests": digests,
                    "resident_floor_bytes": null, "core_seconds_estimate": null, "heavy": null})
            );
        }
        println!(
            "{}",
            serde_json::json!({"pool": plan.pool_digest, "contributions": plan.contributions.len(),
                "distinct_rhs": plan.rhs.len(), "calls": plan.calls.len(), "runner": options.runner,
                "runner_sha256": options.runner_sha256})
        );
        return Ok(());
    }
    if let Some(directory) = &arguments.spill_dir {
        // SAFETY: before this process starts any thread of its own.
        unsafe { std::env::set_var("RUSTRED_TRACE_SPILL_DIR", directory) };
    }
    if let Some(bound) = arguments.memory_gb {
        eprintln!(
            "rustred p-batch: --memory-gb {bound} recorded (the in-call bound comes with chunk1)"
        );
    }
    let report = match library.batch_run(&plan, arguments.calls.as_ref(), &options) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("rustred p-batch: storage stop: {error}");
            std::process::exit(4);
        }
    };
    println!(
        "{}",
        serde_json::json!({"pool": plan.pool_digest, "calls_run": report.calls.len(),
            "results": report.results.len(), "refused": report.refused.len(), "waiting": report.waiting.len()})
    );
    if !report.refused.is_empty() {
        std::process::exit(3);
    }
    if !report.waiting.is_empty() {
        std::process::exit(4);
    }
    Ok(())
}

/// The highest `outcome-<k>` of a package directory.
fn highest_outcome(package: &Path) -> Option<PathBuf> {
    std::fs::read_dir(package)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let k: u64 = entry
                .file_name()
                .to_str()?
                .strip_prefix("outcome-")?
                .parse()
                .ok()?;
            Some((k, entry.path()))
        })
        .max_by_key(|(k, _)| *k)
        .map(|(_, path)| path)
}

fn check(arguments: &Arguments) -> Result<(), CliError> {
    let library = load(&arguments.library);
    let package = &arguments.target;
    let fail = |detail: String| -> Result<(), CliError> {
        eprintln!("rustred p-batch check: {}: {detail}", package.display());
        std::process::exit(1);
    };
    let (contribution, digest) =
        match library.batch_read_contribution(&package.join(CONTRIBUTION_FILE)) {
            Ok(read) => read,
            Err(error) => return fail(format!("contribution: {error}")),
        };
    let Some(outcome) = highest_outcome(package) else {
        eprintln!(
            "rustred p-batch check: {}: no outcome (MISSING)",
            package.display()
        );
        std::process::exit(4);
    };
    let (result_path, error_path) = (outcome.join(RESULT_FILE), outcome.join(ERROR_FILE));
    if result_path.exists() && error_path.exists() {
        return fail(format!(
            "{} holds result.rpb AND error.json",
            outcome.display()
        ));
    }
    if error_path.exists() {
        match batch_read_error(&error_path) {
            Ok(error) if error.contribution == digest => {
                println!(
                    "{}",
                    serde_json::json!({"contribution": digest, "outcome": "refused",
                    "reason": error.reason, "kind": error.kind, "rhs": error.rhs.tag})
                );
                std::process::exit(3);
            }
            Ok(error) => {
                return fail(format!(
                    "error.json names contribution {}",
                    error.contribution
                ));
            }
            Err(error) => return fail(format!("error.json: {error}")),
        }
    }
    if !result_path.exists() {
        eprintln!(
            "rustred p-batch check: {}: empty highest outcome (MISSING)",
            package.display()
        );
        std::process::exit(4);
    }
    let (result, result_digest) = match library.batch_read_result(&result_path) {
        Ok(read) => read,
        Err(error) => return fail(format!("result: {error}")),
    };
    if result.contribution != digest {
        return fail(format!(
            "result.rpb names contribution {}",
            result.contribution
        ));
    }
    if result.rhs.len() != contribution.rhs.len() {
        return fail("result.rpb has another number of right-hand sides".to_owned());
    }
    for (rhs, reduced) in contribution.rhs.iter().zip(&result.rhs) {
        let expected = match library.batch_rhs_digest(&contribution.options, &rhs.inputs) {
            Ok(expected) => expected,
            Err(error) => return fail(format!("rhs digest: {error}")),
        };
        if reduced.tag != rhs.tag || reduced.rhs_digest != expected {
            return fail(format!(
                "the echo of right-hand side '{}' does not match",
                rhs.tag
            ));
        }
    }
    println!(
        "{}",
        serde_json::json!({"contribution": digest, "outcome": "result", "result": result_digest,
            "rhs": result.rhs.len(), "runner": result.runner, "runner_sha256": result.runner_sha256})
    );
    Ok(())
}
