//! The route (B) runner (owner: pbatch1, B3 / B4; WS/notes/pbatch1/FORMAT.md §1, §8): a pool of contributions is
//! planned, reduced into the spool and assembled into one outcome per contribution; every result equals the reductions
//! of its right-hand sides alone; identical right-hand sides are reduced once; call ids do not depend on the spool;
//! a `--calls` run writes no outcome; a second run resumes from the spool and writes nothing new; an EMPTY outcome is
//! never reused; a declined call goes one by one; a right-hand side failing alone refuses only the contributions that
//! hold it, each with its own tag, and is not rewritten on a rerun.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rustred::algebra::ExactAlgebraLimits;
use rustred::propagator::batch::{
    CONTRIBUTION_FILE, ERROR_FILE, P_BATCH_POOL_SCHEMA, PBatchArithmetic, PBatchContribution,
    PBatchErrorReason, PBatchOptions, PBatchPool, PBatchPoolLibrary, PBatchPoolMember, PBatchRhs,
    PBatchRoute, RESULT_FILE, STATS_FILE, batch_read_error, batch_read_stats, batch_write_pool,
};
use rustred::propagator::batch_run::{PBatchMode, PBatchPlan, PBatchRunOptions};
use rustred::propagator::library::PLibrary;
use rustred::propagator::presentation::PresentationKind;

use super::channels::{Inputs, four_channels, modular_sampled, single, sums, tops};

fn library() -> &'static PLibrary {
    super::basis::mapped_three_with_content()
}

fn scratch(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("p-batch-run-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn contribution(name: &str, rhs: Vec<Inputs>) -> PBatchContribution {
    PBatchContribution {
        name: name.to_owned(),
        options: PBatchOptions {
            loops: 3,
            arithmetic: PBatchArithmetic::Sampled,
            onto_masters: true,
        },
        rhs: rhs
            .into_iter()
            .enumerate()
            .map(|(j, inputs)| PBatchRhs {
                tag: format!("ctx\x1fchannel {j}"),
                inputs,
            })
            .collect(),
    }
}

/// Writes the contributions under `root` and their pool (directories relative to pool.json's directory).
fn pool(root: &Path, contributions: &[PBatchContribution]) -> PBatchPool {
    let mut members = Vec::new();
    for (index, contribution) in contributions.iter().enumerate() {
        let directory = root.join(format!("3L-pbatch-{index}"));
        std::fs::create_dir_all(&directory).unwrap();
        let digest = library()
            .batch_write_contribution(contribution, &directory)
            .unwrap();
        members.push(PBatchPoolMember {
            directory: format!("3L-pbatch-{index}"),
            digest,
        });
    }
    members.sort_by(|a, b| a.digest.cmp(&b.digest));
    let pool = PBatchPool {
        schema: P_BATCH_POOL_SCHEMA.to_owned(),
        level: 3,
        library: PBatchPoolLibrary {
            identity: library().identity(),
            content_digest: library().content_digest().unwrap().digest.clone(),
        },
        contributions: members,
        work: root.join("spool").display().to_string(),
    };
    batch_write_pool(&root.join("pool.json"), &pool).unwrap();
    pool
}

fn options(root: &Path) -> PBatchRunOptions {
    PBatchRunOptions {
        max_rhs: 16,
        max_keys: None,
        mode: PBatchMode::Across,
        runner: "a".repeat(40),
        runner_sha256: "a".repeat(64),
        work: root.join("spool"),
        node_class: Some("itphlies-64".to_owned()),
        memory_gb: Some(48.0),
        chunk_keys: None,
    }
}

fn pending(plan: &PBatchPlan, options: &PBatchRunOptions) -> usize {
    plan.calls
        .iter()
        .map(|call| library().batch_pending(plan, call, options).len())
        .sum()
}

/// Each right-hand side of the result in `outcome` equals its reduction alone (terms, own guards in order).
fn assert_singles(outcome: &Path, contribution: &PBatchContribution) {
    let (result, _) = library()
        .batch_read_result(&outcome.join(RESULT_FILE))
        .unwrap();
    assert_eq!(result.rhs.len(), contribution.rhs.len());
    for (rhs, reduced) in contribution.rhs.iter().zip(&result.rhs) {
        let alone = single(rhs.inputs.clone(), modular_sampled());
        assert_eq!(reduced.tag, rhs.tag);
        assert_eq!(reduced.terms, alone.terms, "{}", rhs.tag);
        assert_eq!(reduced.guards, alone.nonzero_conditions, "{}", rhs.tag);
    }
    let stats = batch_read_stats(&outcome.join(STATS_FILE)).unwrap();
    assert_eq!(
        stats
            .rhs
            .iter()
            .map(|r| (r.tag.as_str(), r.input_pairs))
            .collect::<Vec<_>>(),
        contribution
            .rhs
            .iter()
            .map(|r| (r.tag.as_str(), r.inputs.len() as u64))
            .collect::<Vec<_>>()
    );
}

#[test]
fn the_runner_gives_each_contribution_its_singles_dedupes_and_resumes() {
    let root = scratch("singles");
    let four = four_channels();
    // A and B share one right-hand side (four[1]); C has one of its own.
    let contributions = vec![
        contribution("A", vec![four[0].clone(), four[1].clone()]),
        contribution("B", vec![four[2].clone(), four[1].clone()]),
        contribution("C", vec![four[3].clone()]),
    ];
    let pool = pool(&root, &contributions);
    let options = options(&root);
    let plan = library().batch_plan(&pool, &root, &options).unwrap();
    assert_eq!(plan.contributions.len(), 3);
    assert_eq!(
        plan.rhs.len(),
        4,
        "the shared right-hand side is planned once"
    );
    assert!(
        plan.calls.iter().any(|call| call.rhs.len() >= 2),
        "a joint call"
    );
    assert_eq!(pending(&plan, &options), 4);
    // A `--calls` run of the first call: spool entries, no outcome.
    let first: BTreeSet<u64> = [plan.calls[0].id].into();
    let report = library().batch_run(&plan, Some(&first), &options).unwrap();
    assert_eq!(report.calls.len(), 1);
    assert!(report.results.is_empty() && report.refused.is_empty());
    assert!(
        plan.directories
            .iter()
            .all(|d| !d.join("outcome-1").exists())
    );
    // The call ids do not depend on the spool.
    let replanned = library().batch_plan(&pool, &root, &options).unwrap();
    assert_eq!(replanned.calls, plan.calls);
    assert_eq!(pending(&replanned, &options), 4 - plan.calls[0].rhs.len());
    // The assembling run reduces the rest and writes every outcome.
    let report = library().batch_run(&replanned, None, &options).unwrap();
    assert_eq!(report.results.len(), 3);
    // The calls' figures are measured.
    assert!(!report.calls.is_empty());
    assert!(report.calls.iter().all(|call| call.cpu_seconds >= 0.0));
    assert!(report.calls.iter().any(|call| call.anon_peak_bytes > 0));
    assert_eq!(report.resource_stops, 0);
    assert!(report.refused.is_empty() && report.waiting.is_empty());
    for (index, contribution) in plan.contributions.iter().enumerate() {
        let outcome = plan.directories[index].join("outcome-1");
        assert_singles(&outcome, contribution);
        assert!(!outcome.join(ERROR_FILE).exists());
    }
    let routes: Vec<PBatchRoute> = plan
        .directories
        .iter()
        .flat_map(|d| {
            batch_read_stats(&d.join("outcome-1").join(STATS_FILE))
                .unwrap()
                .rhs
        })
        .map(|rhs| rhs.route)
        .collect();
    assert!(routes.contains(&PBatchRoute::Joint));
    // Resume: nothing left to reduce, nothing new written.
    let again = library().batch_plan(&pool, &root, &options).unwrap();
    assert_eq!(pending(&again, &options), 0);
    let report = library().batch_run(&again, None, &options).unwrap();
    assert!(report.calls.is_empty() && report.results.is_empty() && report.refused.is_empty());
    assert!(
        plan.directories
            .iter()
            .all(|d| !d.join("outcome-2").exists())
    );
    // Another runner binary has its own spool: everything is pending again.
    let other = PBatchRunOptions {
        runner_sha256: "b".repeat(64),
        ..options.clone()
    };
    assert_eq!(
        pending(&library().batch_plan(&pool, &root, &other).unwrap(), &other),
        4
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_empty_outcome_is_never_reused() {
    let root = scratch("empty");
    let four = four_channels();
    let pool = pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let options = options(&root);
    let plan = library().batch_plan(&pool, &root, &options).unwrap();
    // A stopped writer left outcome-1 with stats.json alone (EMPTY) and a temporary file.
    let stale = plan.directories[0].join("outcome-1");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join(STATS_FILE), "{}\n").unwrap();
    std::fs::write(stale.join("result.rpb.tmp.1.0"), "partial").unwrap();
    let report = library().batch_run(&plan, None, &options).unwrap();
    assert_eq!(report.results, vec![0]);
    assert!(!stale.join(RESULT_FILE).exists());
    assert_singles(
        &plan.directories[0].join("outcome-2"),
        &plan.contributions[0],
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_declined_call_goes_one_by_one() {
    let root = scratch("declined");
    let context = super::channels::library().coefficient_context();
    let top = tops(3)[0];
    let [sum, other] = sums(top);
    let (presentation, key, _) = sum[0].clone();
    // The library's fixed mix weights of two channels (its LCG).
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut lambda = || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) % 1_000_003 + 1
    };
    let (l0, l1) = (lambda(), lambda());
    let cancelling = context
        .try_div(
            &context.integer(-(l0 as i64)),
            &context.integer(l1 as i64),
            ExactAlgebraLimits::default(),
        )
        .unwrap();
    // The planner puts the heavier right-hand side first (input count): the 3-input one is channel 0 (weight
    // lambda_0, value 1 at the key), the 2-input one channel 1 (value -lambda_0 / lambda_1): they cancel in the mix.
    let pair = vec![
        vec![
            (presentation, key.clone(), context.one()),
            sum[1].clone(),
            sum[2].clone(),
        ],
        vec![(presentation, key, cancelling), other[0].clone()],
    ];
    let pool = pool(&root, &[contribution("P", pair)]);
    let options = options(&root);
    let plan = library().batch_plan(&pool, &root, &options).unwrap();
    assert_eq!(plan.calls.len(), 1);
    let report = library().batch_run(&plan, None, &options).unwrap();
    assert_eq!(report.results.len(), 1);
    assert_eq!(report.calls[0].outcome, "one_by_one:mix_vanishes_at_probes");
    let outcome = plan.directories[0].join("outcome-1");
    assert_singles(&outcome, &plan.contributions[0]);
    let stats = batch_read_stats(&outcome.join(STATS_FILE)).unwrap();
    assert!(
        stats
            .rhs
            .iter()
            .all(|rhs| rhs.route == PBatchRoute::OneByOne
                && rhs.reason.as_deref() == Some("mix_vanishes_at_probes"))
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_right_hand_side_failing_alone_refuses_only_its_contributions() {
    let root = scratch("refused");
    let four = four_channels();
    let two = super::channels::library()
        .presentations()
        .iter()
        .find(|p| p.loops == 2 && matches!(p.kind, PresentationKind::Top { .. }))
        .map(|p| p.id)
        .unwrap();
    // Inputs of two loop counts: MixedDimension when reduced alone (deterministic). Held by two contributions at
    // different positions (so with different tags).
    let mut bad = four[0].clone();
    bad.extend(sums(two)[0].clone());
    let contributions = vec![
        contribution("good", vec![four[0].clone(), four[1].clone()]),
        contribution("bad", vec![four[2].clone(), bad.clone()]),
        contribution("bad too", vec![bad]),
        contribution("other", vec![four[3].clone()]),
    ];
    let pool = pool(&root, &contributions);
    let options = options(&root);
    let plan = library().batch_plan(&pool, &root, &options).unwrap();
    let report = library().batch_run(&plan, None, &options).unwrap();
    assert_eq!(report.results.len(), 2);
    assert_eq!(report.refused.len(), 2);
    for &refused in &report.refused {
        let contribution = &plan.contributions[refused];
        assert!(contribution.name.starts_with("bad"));
        let outcome = plan.directories[refused].join("outcome-1");
        assert!(!outcome.join(RESULT_FILE).exists());
        let error = batch_read_error(&outcome.join(ERROR_FILE)).unwrap();
        assert_eq!(error.reason, PBatchErrorReason::Deterministic);
        assert_eq!(error.kind, "MixedDimension");
        assert_eq!(error.contribution, plan.digests[refused]);
        assert_eq!(
            &error.rhs.tag,
            &contribution.rhs.last().unwrap().tag,
            "its own tag"
        );
        assert_eq!(error.node_class.as_deref(), Some("itphlies-64"));
        assert_eq!(error.bound_gib, Some(48.0));
    }
    for &index in &report.results {
        assert_singles(
            &plan.directories[index].join("outcome-1"),
            &plan.contributions[index],
        );
    }
    // The deterministic failure is kept: a rerun reduces nothing and writes nothing new.
    let again = library().batch_plan(&pool, &root, &options).unwrap();
    assert_eq!(pending(&again, &options), 0);
    let report = library().batch_run(&again, None, &options).unwrap();
    assert!(report.results.is_empty() && report.refused.is_empty() && report.waiting.is_empty());
    assert!(
        plan.directories
            .iter()
            .all(|d| !d.join("outcome-2").exists())
    );
    assert!(
        plan.directories
            .iter()
            .all(|d| d.join(CONTRIBUTION_FILE).exists())
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_pool_of_another_level_or_a_changed_contribution_is_refused() {
    let root = scratch("level");
    let four = four_channels();
    let mut pool = pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let options = options(&root);
    pool.level = 4;
    assert!(library().batch_plan(&pool, &root, &options).is_err());
    pool.level = 3;
    pool.contributions[0].digest = "0".repeat(64);
    assert!(library().batch_plan(&pool, &root, &options).is_err());
    std::fs::remove_dir_all(&root).unwrap();
}

/// `rustred p-batch plan | run | check` on a package written to disk (scope 1-3, with its content manifest): the
/// plan's objects parse, a `--calls` run writes no outcome, the assembling run writes one result per contribution,
/// `check` verifies each and reports a package without an outcome as MISSING. A binary built from a dirty tree
/// refuses `run` (exit 6) and the rest is then not run.
#[test]
fn the_cli_plans_runs_and_checks_a_pool() {
    use rustred_app::propagator::{
        PLibraryOptions, PLibrarySource, load_p_library, write_p_library,
    };
    let root = scratch("cli");
    let package = root.join("p-library");
    write_p_library(super::basis::assembled_three(), &package).unwrap();
    let library = load_p_library(
        PLibrarySource::Directory(package.clone()),
        &PLibraryOptions {
            verify_descent: false,
        },
    )
    .unwrap();
    let content = library.content_digest().unwrap().digest.clone();
    let four = four_channels();
    let contributions = [
        contribution("A", vec![four[0].clone(), four[1].clone()]),
        contribution("B", vec![four[3].clone()]),
    ];
    let mut members = Vec::new();
    for (index, contribution) in contributions.iter().enumerate() {
        let directory = root.join(format!("3L-pbatch-{index}"));
        std::fs::create_dir_all(&directory).unwrap();
        let digest = library
            .batch_write_contribution(contribution, &directory)
            .unwrap();
        members.push(PBatchPoolMember {
            directory: format!("3L-pbatch-{index}"),
            digest,
        });
    }
    members.sort_by(|a, b| a.digest.cmp(&b.digest));
    let pool = PBatchPool {
        schema: P_BATCH_POOL_SCHEMA.to_owned(),
        level: 3,
        library: PBatchPoolLibrary {
            identity: library.identity(),
            content_digest: content,
        },
        contributions: members,
        work: root.join("spool").display().to_string(),
    };
    let pool_file = root.join("pool.json");
    batch_write_pool(&pool_file, &pool).unwrap();
    let (package_arg, pool_arg) = (
        package.display().to_string(),
        pool_file.display().to_string(),
    );
    let cli = |arguments: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_rustred"))
            .arg("p-batch")
            .args(arguments)
            .output()
            .unwrap()
    };
    let objects = |output: &std::process::Output| -> Vec<serde_json::Value> {
        serde_json::Deserializer::from_slice(&output.stdout)
            .into_iter::<serde_json::Value>()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let plan = cli(&["plan", &package_arg, &pool_arg]);
    assert_eq!(
        plan.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&plan.stderr)
    );
    let printed = objects(&plan);
    let summary = printed.last().unwrap();
    assert_eq!(summary["contributions"], 2);
    assert_eq!(summary["distinct_rhs"], 3);
    let calls = summary["calls"].as_u64().unwrap() as usize;
    assert_eq!(printed.len(), calls + 1);
    assert!(
        printed[..calls]
            .iter()
            .all(|call| call["pending_rhs"].as_u64().unwrap() > 0)
    );
    eprintln!(
        "p-batch cli test: dirty {} runner {}",
        summary["dirty"], summary["runner"]
    );
    if summary["dirty"] == true {
        let run = cli(&["run", &package_arg, &pool_arg]);
        assert_eq!(run.status.code(), Some(6));
        std::fs::remove_dir_all(&root).unwrap();
        return;
    }
    assert_eq!(summary["runner"].as_str().unwrap().len(), 40);
    let first = cli(&["run", &package_arg, &pool_arg, "--calls", "0"]);
    assert_eq!(
        first.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    for index in 0..2 {
        assert!(!root.join(format!("3L-pbatch-{index}/outcome-1")).exists());
    }
    // A package without an outcome is MISSING for check.
    let missing = cli(&[
        "check",
        &package_arg,
        &root.join("3L-pbatch-0").display().to_string(),
    ]);
    assert_eq!(missing.status.code(), Some(4));
    let assemble = cli(&[
        "run",
        &package_arg,
        &pool_arg,
        "--node-class",
        "itphlies-64",
        "--memory-gb",
        "48",
    ]);
    assert_eq!(
        assemble.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&assemble.stderr)
    );
    let report = objects(&assemble);
    assert_eq!(report[0]["results"], 2);
    for index in 0..2 {
        let directory = root.join(format!("3L-pbatch-{index}"));
        assert!(directory.join("outcome-1").join(RESULT_FILE).exists());
        let check = cli(&["check", &package_arg, &directory.display().to_string()]);
        assert_eq!(
            check.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&check.stderr)
        );
        assert_eq!(objects(&check)[0]["runner"], summary["runner"]);
    }
    // An outcome without its stats.json is an integrity fault for check.
    let stripped = root.join("3L-pbatch-1");
    std::fs::remove_file(stripped.join("outcome-1").join(STATS_FILE)).unwrap();
    let fault = cli(&["check", &package_arg, &stripped.display().to_string()]);
    assert_eq!(fault.status.code(), Some(1));
    // A second assembling run writes nothing new.
    let again = cli(&["run", &package_arg, &pool_arg]);
    assert_eq!(
        again.status.code(),
        Some(6),
        "the stripped package is an integrity fault for the run too"
    );
    assert!(!root.join("3L-pbatch-0/outcome-2").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

/// Review B1: chunk1's `ChunkOverBound` (like a budget stop) is a refusal of resources, never a deterministic one
/// (which would be kept in the spool and make the package final); a refusal of the request stays deterministic.
#[test]
fn chunk_and_budget_stops_are_refusals_of_resources() {
    use rustred::propagator::PresentationId;
    use rustred::propagator::batch_run::batch_error_reason;
    use rustred::propagator::chunking::PChunkRefusal;
    use rustred::propagator::error::PError;
    let over = PError::ChunkOverBound(Box::new(PChunkRefusal {
        presentation: PresentationId(0),
        family: "f".to_owned(),
        powers: vec![1, 1, 1],
        bound_bytes: 1 << 30,
        anon_bytes: 2 << 30,
        baseline_bytes: 0,
        detail: String::new(),
    }));
    assert!(over.is_resource());
    assert_eq!(batch_error_reason(&over), PBatchErrorReason::Resource);
    assert_eq!(
        batch_error_reason(&PError::Unsupported("a refusal of the request".to_owned())),
        PBatchErrorReason::Deterministic
    );
}

/// A library loaded from a package written under `root` (its own instance: chunking can be switched on it without
/// touching the libraries other tests share) and a pool of `contributions` on it; returns (library, package, pool).
fn own_pool(
    root: &Path,
    contributions: &[PBatchContribution],
) -> (std::sync::Arc<PLibrary>, PathBuf, PathBuf) {
    use rustred_app::propagator::{
        PLibraryOptions, PLibrarySource, load_p_library, write_p_library,
    };
    let package = root.join("p-library");
    if !package.exists() {
        write_p_library(super::basis::assembled_three(), &package).unwrap();
    }
    let library = load_p_library(
        PLibrarySource::Directory(package.clone()),
        &PLibraryOptions {
            verify_descent: false,
        },
    )
    .unwrap();
    let mut members = Vec::new();
    for (index, contribution) in contributions.iter().enumerate() {
        let directory = root.join(format!("3L-pbatch-{index}"));
        std::fs::create_dir_all(&directory).unwrap();
        let digest = library
            .batch_write_contribution(contribution, &directory)
            .unwrap();
        members.push(PBatchPoolMember {
            directory: format!("3L-pbatch-{index}"),
            digest,
        });
    }
    members.sort_by(|a, b| a.digest.cmp(&b.digest));
    let pool = PBatchPool {
        schema: P_BATCH_POOL_SCHEMA.to_owned(),
        level: 3,
        library: PBatchPoolLibrary {
            identity: library.identity(),
            content_digest: library.content_digest().unwrap().digest.clone(),
        },
        contributions: members,
        work: root.join("spool").display().to_string(),
    };
    let pool_file = root.join("pool.json");
    batch_write_pool(&pool_file, &pool).unwrap();
    (library, package, pool_file)
}

/// `rustred p-batch <arguments>` with extra environment variables; (exit code, stdout, stderr).
fn cli_with(arguments: &[&str], environment: &[(&str, &str)]) -> (Option<i32>, Vec<u8>, String) {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rustred"));
    command.arg("p-batch").args(arguments);
    for (key, value) in environment {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    (
        output.status.code(),
        output.stdout,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Whether `rustred` was built from a dirty or unknown tree (its plan summary says so): then `run` refuses (exit 6,
/// covered by the_cli_plans_runs_and_checks_a_pool) and the run tests below have nothing to check.
fn dirty_binary(package: &Path, pool_file: &Path) -> bool {
    let (code, stdout, stderr) = cli_with(
        &[
            "plan",
            &package.display().to_string(),
            &pool_file.display().to_string(),
        ],
        &[],
    );
    assert_eq!(code, Some(0), "{stderr}");
    let printed: Vec<serde_json::Value> = serde_json::Deserializer::from_slice(&stdout)
        .into_iter::<serde_json::Value>()
        .collect::<Result<_, _>>()
        .unwrap();
    let dirty = printed.last().unwrap()["dirty"] != false;
    if dirty {
        eprintln!("p-batch cli test skipped: dirty binary (run refuses it with exit 6)");
    }
    dirty
}

/// Gate 2 part 3 (replaces B1's "refused while chunking is on"): with chunking on (here at most 2 keys per chunk, in
/// process, Sorted guards: these calls split) every right-hand side's terms equal its unsplit reduction's and its guards
/// contain the unsplit ones; a split result is written with split=1 and its cut (stats.json: the call's `cuts` and the
/// right-hand side's `cut`); a second run with the same chunking (the same cut) gives byte-identical results.
#[test]
fn a_bounded_run_writes_split_results_with_their_cut_and_repeats_its_bytes() {
    use rustred::propagator::chunking::{PChunkGuards, PChunking};
    use rustred::propagator::library::PReductionRequest;
    let four = four_channels();
    let contributions = [
        contribution("A", vec![four[0].clone(), four[1].clone()]),
        contribution("B", vec![four[3].clone()]),
    ];
    let chunking = PChunking {
        max_keys: 2,
        guards: PChunkGuards::Sorted,
        isolate: false,
        ..PChunking::with_bound_gib(48.0)
    };
    let mut runs = Vec::new();
    let mut split_results = 0;
    for name in ["chunked-1", "chunked-2"] {
        let root = scratch(name);
        let (library, _, pool_file) = own_pool(&root, &contributions);
        let pool = rustred::propagator::batch::batch_read_pool(&pool_file).unwrap();
        let options = options(&root);
        let plan = library.batch_plan(&pool, &root, &options).unwrap();
        library.set_chunking(Some(chunking));
        let report = library.batch_run(&plan, None, &options).unwrap();
        library.set_chunking(None);
        assert_eq!(report.results.len(), 2);
        // Batch 5 PB-7: a call's anon peak is at least its chunks' (chunk1's report of the last call, this thread).
        let chunk_peak =
            rustred::propagator::chunking::last_report().map_or(0, |r| r.anon_peak_bytes);
        assert!(
            report
                .calls
                .iter()
                .map(|call| call.anon_peak_bytes)
                .max()
                .unwrap_or(0)
                >= chunk_peak,
            "the call figures hold the chunks' peak"
        );
        let mut bytes = Vec::new();
        for (index, contribution) in plan.contributions.iter().enumerate() {
            let outcome = plan.directories[index].join("outcome-1");
            bytes.push(std::fs::read(outcome.join(RESULT_FILE)).unwrap());
            let (result, _) = library
                .batch_read_result(&outcome.join(RESULT_FILE))
                .unwrap();
            let stats = batch_read_stats(&outcome.join(STATS_FILE)).unwrap();
            for ((rhs, reduced), figures) in
                contribution.rhs.iter().zip(&result.rhs).zip(&stats.rhs)
            {
                let alone = library
                    .reduce(PReductionRequest {
                        inputs: rhs.inputs.clone(),
                        ..super::channels::template(modular_sampled())
                    })
                    .unwrap();
                assert_eq!(reduced.terms, alone.terms, "{}", rhs.tag);
                assert!(
                    alone
                        .nonzero_conditions
                        .iter()
                        .all(|guard| reduced.guards.contains(guard)),
                    "{}: a guard of the unsplit call is missing",
                    rhs.tag
                );
                let call = stats
                    .calls
                    .iter()
                    .find(|call| call.id == figures.call)
                    .unwrap();
                if reduced.split {
                    split_results += 1;
                    let cut = figures.cut.as_ref().expect("a split result names its cut");
                    assert_eq!(call.cuts.get(&reduced.rhs_digest), Some(cut));
                    assert!(call.split);
                } else {
                    assert!(figures.cut.is_none());
                    assert_eq!(reduced.guards, alone.nonzero_conditions, "{}", rhs.tag);
                }
            }
        }
        runs.push(bytes);
        std::fs::remove_dir_all(&root).unwrap();
    }
    assert!(split_results > 0, "the calls split");
    assert_eq!(runs[0], runs[1], "the same cut gives the same bytes");
}

/// Review B1: `RUSTRED_P_CHUNK_*` in the environment of `rustred p-batch run` change nothing (chunking stays off
/// unless `--memory-gb` is given): the result.rpb bytes and the spool entries equal those of a run without them, byte
/// for byte. Gate 2 part 3: so do those of a run bounded by `--memory-gb 48` (these calls fit one chunk each: a result
/// of one chunk is the unsplit call's).
#[test]
fn chunking_from_the_environment_does_not_reach_the_cli_runner() {
    let four = four_channels();
    let contributions = [
        contribution("A", vec![four[0].clone(), four[1].clone()]),
        contribution("B", vec![four[2].clone(), four[3].clone()]),
    ];
    let chunked = [
        ("RUSTRED_P_CHUNK_MEMORY_GB", "48"),
        ("RUSTRED_P_CHUNK_MAX_KEYS", "1"),
    ];
    let mut runs = Vec::new();
    let bounded: &[&str] = &["--memory-gb", "48"];
    for (name, environment, extra) in [
        ("env-off", &[][..], &[][..]),
        ("env-on", &chunked[..], &[][..]),
        ("bounded", &[][..], bounded),
    ] {
        let root = scratch(name);
        let (_, package, pool_file) = own_pool(&root, &contributions);
        if dirty_binary(&package, &pool_file) {
            std::fs::remove_dir_all(&root).unwrap();
            return;
        }
        let (package_arg, pool_arg) = (
            package.display().to_string(),
            pool_file.display().to_string(),
        );
        let mut arguments = vec!["run", package_arg.as_str(), pool_arg.as_str()];
        arguments.extend_from_slice(extra);
        let (code, _, stderr) = cli_with(&arguments, environment);
        assert_eq!(code, Some(0), "{name}: {stderr}");
        // chunk1 (batch 4): one stderr line names the ignored variables.
        if !std::env::vars().any(|(variable, _)| variable.starts_with("RUSTRED_P_CHUNK_")) {
            let said = stderr.contains("chunking stays off in the runner");
            assert_eq!(said, !environment.is_empty(), "{name}: {stderr}");
            if said {
                assert!(
                    stderr.contains("RUSTRED_P_CHUNK_MEMORY_GB"),
                    "{name}: {stderr}"
                );
            }
        }
        let mut files = std::collections::BTreeMap::new();
        for index in 0..contributions.len() {
            let result = root.join(format!("3L-pbatch-{index}/outcome-1/{RESULT_FILE}"));
            files.insert(format!("result {index}"), std::fs::read(&result).unwrap());
        }
        for level in std::fs::read_dir(root.join("spool")).unwrap() {
            for binary in std::fs::read_dir(level.unwrap().path()).unwrap() {
                for entry in std::fs::read_dir(binary.unwrap().path().join("rhs")).unwrap() {
                    let path = entry.unwrap().path();
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    // `.s` = the call's figures (seconds, CPU, memory): undigested, never byte-stable.
                    if name.ends_with(".s") {
                        continue;
                    }
                    assert!(name.ends_with(".r"), "{name}");
                    files.insert(name, std::fs::read(&path).unwrap());
                }
            }
        }
        runs.push(files);
        std::fs::remove_dir_all(&root).unwrap();
    }
    assert_eq!(runs[0].len(), 2 + 4);
    assert_eq!(runs[0], runs[1]);
    assert_eq!(runs[0], runs[2], "a bounded run of one chunk per call");
}

/// The files of the spool under `root/spool` (none when it does not exist).
fn spool_entries(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.join("spool")];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found
}

/// Review B2: a storage stop inside a call (here the trace spill directory cannot be created: its parent is a file)
/// writes nothing for the call (no spool entry, so no `.e`; no outcome) and stops the run with exit 4, for a
/// `--calls` run and for an assembling run; the same pool then runs with a writable spill directory.
#[test]
fn a_storage_stop_inside_a_call_writes_nothing_and_exits_4() {
    let root = scratch("storage-stop");
    let four = four_channels();
    let contributions = [
        contribution("A", vec![four[0].clone(), four[1].clone()]),
        contribution("B", vec![four[3].clone()]),
    ];
    let (_, package, pool_file) = own_pool(&root, &contributions);
    if dirty_binary(&package, &pool_file) {
        std::fs::remove_dir_all(&root).unwrap();
        return;
    }
    let (package_arg, pool_arg) = (
        package.display().to_string(),
        pool_file.display().to_string(),
    );
    let blocker = root.join("not-a-directory");
    std::fs::write(&blocker, b"").unwrap();
    let bad = blocker.join("spill").display().to_string();
    // Every recorded op goes to the spill file at once (tests only), so these small calls spill too.
    let spill_at_once = [("RUSTRED_TRACE_SPILL_BLOCK_OPS", "1")];
    for arguments in [
        vec![
            "run",
            &package_arg,
            &pool_arg,
            "--calls",
            "0",
            "--spill-dir",
            &bad,
        ],
        vec![
            "run",
            &package_arg,
            &pool_arg,
            "--calls",
            "1",
            "--spill-dir",
            &bad,
        ],
        vec!["run", &package_arg, &pool_arg, "--spill-dir", &bad],
    ] {
        let (code, _, stderr) = cli_with(&arguments, &spill_at_once);
        assert_eq!(code, Some(4), "{arguments:?}: {stderr}");
        assert!(stderr.contains("storage stop"), "{stderr}");
        assert_eq!(spool_entries(&root), Vec::<PathBuf>::new(), "{arguments:?}");
        for index in 0..contributions.len() {
            assert!(!root.join(format!("3L-pbatch-{index}/outcome-1")).exists());
        }
    }
    let good = root.join("spill").display().to_string();
    let (code, _, stderr) = cli_with(
        &["run", &package_arg, &pool_arg, "--spill-dir", &good],
        &spill_at_once,
    );
    assert_eq!(code, Some(0), "{stderr}");
    for index in 0..contributions.len() {
        assert!(
            root.join(format!("3L-pbatch-{index}/outcome-1/{RESULT_FILE}"))
                .exists()
        );
    }
    assert!(
        spool_entries(&root)
            .iter()
            .all(|path| path.extension().is_some_and(|e| e == "r" || e == "s"))
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// Review B3: two contributions of one pool that differ only in `onto_masters` (same level, same presentation) never
/// share a call: each right-hand side is reduced with its own options, its result equals its reduction alone with
/// them. Without the options in the planner's group both would go into one joint call with the first one's template.
#[test]
fn right_hand_sides_of_different_options_never_share_a_call() {
    use rustred::propagator::library::PReductionRequest;
    let root = scratch("options");
    let four = four_channels();
    let onto = contribution("onto", vec![four[0].clone()]);
    let mut raw = contribution("raw", vec![four[1].clone()]);
    raw.options.onto_masters = false;
    let reduced = |inputs: &Inputs, onto_masters: bool| {
        library()
            .reduce(PReductionRequest {
                inputs: inputs.clone(),
                onto_masters,
                ..super::channels::template(modular_sampled())
            })
            .unwrap()
    };
    // The test shows something: on these inputs the two options give different terms.
    assert_ne!(
        reduced(&four[1], false).terms,
        reduced(&four[1], true).terms
    );
    let pool = pool(&root, &[onto, raw]);
    let options = options(&root);
    let plan = library().batch_plan(&pool, &root, &options).unwrap();
    assert_eq!(plan.rhs.len(), 2);
    assert_eq!(plan.rhs[0].presentations, plan.rhs[1].presentations);
    assert_eq!(plan.calls.len(), 2, "one call per options line");
    let report = library().batch_run(&plan, None, &options).unwrap();
    assert_eq!(report.results.len(), 2);
    for (index, contribution) in plan.contributions.iter().enumerate() {
        let (result, _) = library()
            .batch_read_result(&plan.directories[index].join("outcome-1").join(RESULT_FILE))
            .unwrap();
        let alone = reduced(
            &contribution.rhs[0].inputs,
            contribution.options.onto_masters,
        );
        assert_eq!(result.rhs[0].terms, alone.terms, "{}", contribution.name);
        assert_eq!(
            result.rhs[0].guards, alone.nonzero_conditions,
            "{}",
            contribution.name
        );
    }
    std::fs::remove_dir_all(&root).unwrap();
}

/// Gate 2 (FORMAT copy c §8): a usage or input error of plan, run or check exits 2 with an empty stdout (never 4,
/// which reads as MISSING / rerun safe). Parsing comes first, so no library is needed.
#[test]
fn usage_errors_exit_2_with_an_empty_stdout() {
    for arguments in [
        vec![
            "run",
            "/nonexistent",
            "/nonexistent/pool.json",
            "--max-rhs=16",
        ],
        vec![
            "run",
            "/nonexistent",
            "/nonexistent/pool.json",
            "--calls",
            "1, 2",
        ],
        vec![
            "plan",
            "/nonexistent",
            "/nonexistent/pool.json",
            "--memory-gb",
            "48G",
        ],
        // Review R4-N5: a bound is a finite number of GiB above 0.
        vec![
            "run",
            "/nonexistent",
            "/nonexistent/pool.json",
            "--memory-gb",
            "0",
        ],
        vec![
            "run",
            "/nonexistent",
            "/nonexistent/pool.json",
            "--memory-gb",
            "-1",
        ],
        vec![
            "run",
            "/nonexistent",
            "/nonexistent/pool.json",
            "--memory-gb",
            "nan",
        ],
        vec![
            "run",
            "/nonexistent",
            "/nonexistent/pool.json",
            "--memory-gb",
            "inf",
        ],
        vec!["check", "/nonexistent", "/nonexistent/package", "--bogus"],
        vec!["check", "/nonexistent"],
        vec!["frobnicate", "/nonexistent", "/nonexistent/pool.json"],
    ] {
        let (code, stdout, stderr) = cli_with(&arguments, &[]);
        assert_eq!(code, Some(2), "{arguments:?}: {stderr}");
        assert!(stdout.is_empty(), "{arguments:?}");
        assert!(!stderr.trim().is_empty(), "{arguments:?}");
    }
}

/// Gate 2 (FORMAT copy c §8, review N1): a `.e` is written once; a second refusal of the same right-hand side that
/// differs only in `reproduce`, `bound_gib`, `chunk_keys` and `node_class` is the same refusal (the spool's bytes stay), one of
/// another kind or text is an integrity stop (and the bytes stay too).
#[test]
fn a_second_refusal_is_kept_when_equal_and_an_integrity_stop_otherwise() {
    use rustred::propagator::batch::{P_BATCH_ERROR_SCHEMA, PBatchError, PBatchErrorRhs};
    use rustred::propagator::batch_run::{batch_is_integrity_stop, batch_write_spool_failure};
    let root = scratch("second-refusal");
    let digest = "d".repeat(64);
    let first = PBatchError {
        schema: P_BATCH_ERROR_SCHEMA.to_owned(),
        contribution: String::new(),
        reason: PBatchErrorReason::Deterministic,
        rhs: PBatchErrorRhs {
            tag: String::new(),
            rhs_digest: digest.clone(),
        },
        kind: "MixedDimension".to_owned(),
        text: "inputs of two loop counts".to_owned(),
        reproduce: "p5l_library reduce ... (first)".to_owned(),
        bound_gib: Some(48.0),
        chunk_keys: None,
        node_class: Some("itphlies-64".to_owned()),
        runner: "a".repeat(40),
        runner_sha256: "a".repeat(64),
    };
    batch_write_spool_failure(&root, &digest, &first).unwrap();
    let path = root.join(format!("{digest}.e"));
    let bytes = std::fs::read(&path).unwrap();
    let same = PBatchError {
        reproduce: "p5l_library reduce ... (second)".to_owned(),
        bound_gib: Some(96.0),
        chunk_keys: Some(4096),
        node_class: Some("ubelix-96".to_owned()),
        ..first.clone()
    };
    batch_write_spool_failure(&root, &digest, &same).unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        bytes,
        "the spool's bytes stay"
    );
    let other = PBatchError {
        kind: "OutsideBox".to_owned(),
        ..first.clone()
    };
    let error = batch_write_spool_failure(&root, &digest, &other).unwrap_err();
    assert!(batch_is_integrity_stop(&error), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(std::fs::read_dir(&root).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".tmp.")
    }));
    std::fs::remove_dir_all(&root).unwrap();
}

/// Batch 5 (fit-first, the batch-5 defaults audit): error.json echoes `--chunk-keys N` beside the bound (`chunk_keys`), and
/// an error.json written before the field existed reads with `chunk_keys` null.
#[test]
fn error_json_echoes_chunk_keys_and_reads_files_without_it() {
    use rustred::propagator::batch::{
        P_BATCH_ERROR_SCHEMA, PBatchError, PBatchErrorRhs, batch_read_error,
    };
    use rustred::propagator::batch_run::batch_write_spool_failure;
    let root = scratch("chunk-keys-echo");
    let digest = "e".repeat(64);
    let error = PBatchError {
        schema: P_BATCH_ERROR_SCHEMA.to_owned(),
        contribution: String::new(),
        reason: PBatchErrorReason::Deterministic,
        rhs: PBatchErrorRhs {
            tag: String::new(),
            rhs_digest: digest.clone(),
        },
        kind: "MixedDimension".to_owned(),
        text: "inputs of two loop counts".to_owned(),
        reproduce: "p5l_library reduce ...".to_owned(),
        bound_gib: Some(48.0),
        chunk_keys: Some(4096),
        node_class: Some("itphlies-64".to_owned()),
        runner: "a".repeat(40),
        runner_sha256: "a".repeat(64),
    };
    batch_write_spool_failure(&root, &digest, &error).unwrap();
    let path = root.join(format!("{digest}.e"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("\"chunk_keys\": 4096") || text.contains("\"chunk_keys\":4096"),
        "{text}"
    );
    assert_eq!(batch_read_error(&path).unwrap().chunk_keys, Some(4096));
    // A file of an earlier runner, without the field.
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value.as_object_mut().unwrap().remove("chunk_keys");
    let old = root.join("old-error.json");
    std::fs::write(&old, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    let read = batch_read_error(&old).unwrap();
    assert_eq!(read.chunk_keys, None);
    assert_eq!(read.bound_gib, Some(48.0));
    std::fs::remove_dir_all(&root).unwrap();
}

/// Batch 5 (C11): without `--chunk-keys` the field is NOT written: error.json and the spool `.e` have the bytes 09ab6ddc3
/// (batch 4, before the field) writes for the same refusal, so a reader older than the field still reads them; with the
/// flag the field is written beside the bound.
#[test]
fn without_chunk_keys_an_error_file_has_the_bytes_of_the_runner_before_the_field() {
    use rustred::propagator::batch::{
        P_BATCH_ERROR_SCHEMA, PBatchError, PBatchErrorRhs, batch_write_error,
    };
    use rustred::propagator::batch_run::batch_write_spool_failure;
    let root = scratch("chunk-keys-omitted");
    let digest = "e".repeat(64);
    let (runner, runner_sha256) = ("a".repeat(40), "a".repeat(64));
    let error = PBatchError {
        schema: P_BATCH_ERROR_SCHEMA.to_owned(),
        contribution: String::new(),
        reason: PBatchErrorReason::Deterministic,
        rhs: PBatchErrorRhs {
            tag: String::new(),
            rhs_digest: digest.clone(),
        },
        kind: "MixedDimension".to_owned(),
        text: "inputs of two loop counts".to_owned(),
        reproduce: "p5l_library reduce ...".to_owned(),
        bound_gib: Some(48.0),
        chunk_keys: None,
        node_class: Some("itphlies-64".to_owned()),
        runner: runner.clone(),
        runner_sha256: runner_sha256.clone(),
    };
    // 09ab6ddc3's bytes: serde_json::to_string_pretty of its PBatchError (these fields, in this order, no chunk_keys)
    // and a newline (its write_json_once).
    let with = |chunk_keys: &str| {
        format!(
            "{{\n  \"schema\": \"rustred.p-batch-error.v1\",\n  \"contribution\": \"\",\n  \"reason\": \"deterministic\",\n  \
             \"rhs\": {{\n    \"tag\": \"\",\n    \"rhs_digest\": \"{digest}\"\n  }},\n  \"kind\": \"MixedDimension\",\n  \
             \"text\": \"inputs of two loop counts\",\n  \"reproduce\": \"p5l_library reduce ...\",\n  \"bound_gib\": 48.0,\n\
             {chunk_keys}  \"node_class\": \"itphlies-64\",\n  \"runner\": \"{runner}\",\n  \"runner_sha256\": \
             \"{runner_sha256}\"\n}}\n"
        )
    };
    let before_the_field = with("");
    batch_write_spool_failure(&root, &digest, &error).unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join(format!("{digest}.e"))).unwrap(),
        before_the_field
    );
    let outcome = root.join("outcome-1");
    std::fs::create_dir_all(&outcome).unwrap();
    batch_write_error(&outcome, &error).unwrap();
    assert_eq!(
        std::fs::read_to_string(outcome.join(ERROR_FILE)).unwrap(),
        before_the_field
    );
    // With the flag: the same bytes and the field after the bound.
    let flagged = root.join("outcome-2");
    std::fs::create_dir_all(&flagged).unwrap();
    batch_write_error(
        &flagged,
        &PBatchError {
            chunk_keys: Some(4096),
            ..error.clone()
        },
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(flagged.join(ERROR_FILE)).unwrap(),
        with("  \"chunk_keys\": 4096,\n")
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// Batch 5 (C12): `RUSTRED_P_CHECK_CONTENT=off` is not applied by p-batch (it verifies a recorded manifest anyway), and
/// one stderr line says so, naming the variable; no such line when the variable is unset, `present` or `require` (both
/// applied).
#[test]
fn p_check_content_off_is_named_on_stderr_as_not_applied() {
    let root = scratch("content-off");
    let four = four_channels();
    let (_, package, pool_file) = own_pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let (package_arg, pool_arg) = (
        package.display().to_string(),
        pool_file.display().to_string(),
    );
    let plan = |value: Option<&str>| {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rustred"));
        command.args(["p-batch", "plan", &package_arg, &pool_arg]);
        match value {
            Some(value) => command.env("RUSTRED_P_CHECK_CONTENT", value),
            None => command.env_remove("RUSTRED_P_CHECK_CONTENT"),
        };
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(0), "{value:?}: {stderr}");
        stderr
    };
    let stderr = plan(Some("off"));
    assert_eq!(stderr.matches("not applied").count(), 1, "{stderr}");
    assert!(
        stderr.contains(
            "rustred p-batch: RUSTRED_P_CHECK_CONTENT=off not applied: p-batch verifies a recorded p-content.json at \
             load (present)"
        ),
        "{stderr}"
    );
    for value in [None, Some("present"), Some("require")] {
        let stderr = plan(value);
        assert!(!stderr.contains("not applied"), "{value:?}: {stderr}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}

/// Batch 5 EN-5: `rustred p-batch` verifies a RECORDED content manifest at load, without RUSTRED_P_CHECK_CONTENT: a package
/// whose p-content.json does not match its files is refused (exit 6, empty stdout); the same package with the true manifest,
/// and without one (the digest computed from the files), plans.
#[test]
fn the_runner_verifies_a_recorded_content_manifest_at_load() {
    use rustred_app::propagator::P_CONTENT_FILE;
    let root = scratch("en5");
    let four = four_channels();
    let (_, package, pool_file) = own_pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let (package_arg, pool_arg) = (
        package.display().to_string(),
        pool_file.display().to_string(),
    );
    let (code, _, stderr) = cli_with(&["plan", &package_arg, &pool_arg], &[]);
    assert_eq!(code, Some(0), "the true manifest: {stderr}");
    let manifest_path = package.join(P_CONTENT_FILE);
    let original = std::fs::read_to_string(&manifest_path).unwrap();
    let mut manifest: serde_json::Value = serde_json::from_str(&original).unwrap();
    manifest["files"][0]["blake3"] = serde_json::Value::String("0".repeat(64));
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let (code, stdout, stderr) = cli_with(&["plan", &package_arg, &pool_arg], &[]);
    assert_eq!(
        code,
        Some(6),
        "a wrong manifest is refused at load: {stderr}"
    );
    assert!(stdout.is_empty());
    assert!(
        stderr.contains("refused at load") && stderr.contains(P_CONTENT_FILE),
        "{stderr}"
    );
    // Without the manifest: the digest is computed from the files (the same as the true manifest's), the pool plans.
    std::fs::remove_file(&manifest_path).unwrap();
    let (code, _, stderr) = cli_with(&["plan", &package_arg, &pool_arg], &[]);
    assert_eq!(code, Some(0), "without the manifest: {stderr}");
    std::fs::remove_dir_all(&root).unwrap();
}

/// Gate 2 (FORMAT copy c §8): a `.r` and a `.e` for one right-hand side in the spool is an integrity stop: `run`
/// exits 6 before anything is written (no new outcome).
#[test]
fn a_spool_with_a_result_and_a_refusal_of_one_rhs_is_an_integrity_stop() {
    let root = scratch("r-and-e");
    let four = four_channels();
    let contributions = [contribution("A", vec![four[0].clone()])];
    let (_, package, pool_file) = own_pool(&root, &contributions);
    if dirty_binary(&package, &pool_file) {
        std::fs::remove_dir_all(&root).unwrap();
        return;
    }
    let (package_arg, pool_arg) = (
        package.display().to_string(),
        pool_file.display().to_string(),
    );
    let (code, _, stderr) = cli_with(&["run", &package_arg, &pool_arg], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    let entries = spool_entries(&root);
    let results: Vec<&PathBuf> = entries
        .iter()
        .filter(|path| path.extension().is_some_and(|e| e == "r"))
        .collect();
    assert_eq!(results.len(), 1);
    let result = results[0];
    let refusal = result.with_extension("e");
    std::fs::write(
        &refusal,
        b"{\"schema\": \"rustred.p-batch-error.v1\", \"note\": \"a refusal beside a result\"}\n",
    )
    .unwrap();
    // The package already has its result: a rerun would write nothing; with the conflict it stops (exit 6).
    let (code, stdout, stderr) = cli_with(&["run", &package_arg, &pool_arg], &[]);
    assert_eq!(code, Some(6), "{stderr}");
    assert!(stderr.contains("integrity"), "{stderr}");
    assert!(stdout.is_empty());
    assert!(!root.join("3L-pbatch-0/outcome-2").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

/// Gate 2 (review N2, coordinator 17:28Z): a library with Custom owners of an arity the binary lacks is refused at
/// planning (a refusal of the binary: `rustred p-batch` exits 6), before anything is reduced or written; never a
/// deterministic refusal of a right-hand side. The binary's arities are injected (this build has the library's).
#[test]
fn a_binary_without_an_owner_arity_of_the_library_is_refused_before_anything_is_written() {
    use rustred::propagator::batch_run::batch_is_refusal_stop;
    let compiled = rustred::compiled_runtime_arities();
    assert!(library().uncompiled_owner_arities(compiled).is_empty());
    let needed = library().uncompiled_owner_arities(&[]);
    assert!(!needed.is_empty(), "the test library has Custom programs");
    let lacking: Vec<usize> = compiled
        .iter()
        .copied()
        .filter(|arity| !needed.contains(arity))
        .collect();
    let root = scratch("arity");
    let four = four_channels();
    let pool = pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let options = options(&root);
    let Err(error) = library().batch_plan_with_arities(&pool, &root, &options, &lacking) else {
        panic!("a library needing arities the binary lacks was planned");
    };
    assert!(batch_is_refusal_stop(&error), "{error}");
    assert!(error.to_string().contains("arities"), "{error}");
    assert!(!root.join("spool").exists());
    assert!(!root.join("3L-pbatch-0/outcome-1").exists());
    // With the library's arities the same pool runs.
    let plan = library()
        .batch_plan_with_arities(&pool, &root, &options, compiled)
        .unwrap();
    assert_eq!(
        library()
            .batch_run(&plan, None, &options)
            .unwrap()
            .results
            .len(),
        1
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// Review N15a: a pool naming another library content digest is refused at planning.
#[test]
fn a_pool_of_another_library_content_is_refused() {
    let root = scratch("content");
    let four = four_channels();
    let mut pool = pool(&root, &[contribution("A", vec![four[0].clone()])]);
    pool.library.content_digest = format!("blake3:{}", "0".repeat(64));
    assert!(library().batch_plan(&pool, &root, &options(&root)).is_err());
    std::fs::remove_dir_all(&root).unwrap();
}

/// Review I-N9: route (B) JSON refuses unknown fields (pool.json here) before the v1 freeze.
#[test]
fn a_pool_file_with_an_unknown_field_is_refused() {
    let root = scratch("unknown-field");
    let four = four_channels();
    pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let path = root.join("pool.json");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replacen('{', "{\"comment\": \"not a field\", ", 1),
    )
    .unwrap();
    assert!(rustred::propagator::batch::batch_read_pool(&path).is_err());
    std::fs::remove_dir_all(&root).unwrap();
}

/// Gate 2 part 2: a call run by a `--calls` process leaves its figures beside its spool entries (`<rhs_digest>.s`), and
/// the assembling run puts them into stats.json (calls, members, union keys, share): before, `calls` was empty and the
/// members 0 whenever the calls ran in other processes, i.e. in the documented protocol.
#[test]
fn stats_json_carries_the_figures_of_calls_run_by_other_processes() {
    let root = scratch("call-figures");
    let four = four_channels();
    let contributions = [
        contribution("A", vec![four[0].clone(), four[1].clone()]),
        contribution("B", vec![four[3].clone()]),
    ];
    let (_, package, pool_file) = own_pool(&root, &contributions);
    if dirty_binary(&package, &pool_file) {
        std::fs::remove_dir_all(&root).unwrap();
        return;
    }
    let (package_arg, pool_arg) = (
        package.display().to_string(),
        pool_file.display().to_string(),
    );
    for call in ["0", "1"] {
        // Review N14: the call records the RUSTRED_* switches of its process.
        let (code, _, stderr) = cli_with(
            &["run", &package_arg, &pool_arg, "--calls", call],
            &[("RUSTRED_PBATCH_TEST_SWITCH", "on")],
        );
        assert_eq!(code, Some(0), "{stderr}");
    }
    let entries = spool_entries(&root);
    let sidecars = entries
        .iter()
        .filter(|path| path.extension().is_some_and(|e| e == "s"))
        .count();
    assert_eq!(sidecars, 3, "{entries:?}");
    let (code, _, stderr) = cli_with(&["run", &package_arg, &pool_arg], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    for index in 0..contributions.len() {
        let stats =
            batch_read_stats(&root.join(format!("3L-pbatch-{index}/outcome-1/{STATS_FILE}")))
                .unwrap();
        assert_eq!(stats.calls.len(), 1, "{index}");
        let call = &stats.calls[0];
        assert_eq!(
            call.environment
                .get("RUSTRED_PBATCH_TEST_SWITCH")
                .map(String::as_str),
            Some("on")
        );
        assert!(
            call.rhs >= 1 && call.union_keys > 0 && call.input_pairs > 0,
            "{call:?}"
        );
        for rhs in &stats.rhs {
            assert_eq!(rhs.call, call.id);
            assert_eq!(rhs.members, call.rhs);
            assert_eq!(rhs.union_keys, call.union_keys);
            assert!(rhs.share > 0.0 && rhs.share <= 1.0);
        }
    }
    std::fs::remove_dir_all(&root).unwrap();
}

/// Review N3: `--calls` naming an id the plan does not have is an input error (exit 2), nothing is written.
#[test]
fn an_unknown_call_id_exits_2() {
    let root = scratch("unknown-call");
    let four = four_channels();
    let (_, package, pool_file) = own_pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let (code, stdout, stderr) = cli_with(
        &[
            "run",
            &package.display().to_string(),
            &pool_file.display().to_string(),
            "--calls",
            "0,7",
        ],
        &[],
    );
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stdout.is_empty());
    assert!(spool_entries(&root).is_empty());
    std::fs::remove_dir_all(&root).unwrap();
}

/// Review N10: a package in an INTEGRITY state (here an error.json without its stats.json) stops `run` before anything
/// is written: exit 6, no new outcome, no spool entry.
#[test]
fn a_package_in_an_integrity_state_stops_the_run_before_it_writes() {
    use rustred::propagator::batch::{P_BATCH_ERROR_SCHEMA, PBatchError, PBatchErrorRhs};
    let root = scratch("integrity-first");
    let four = four_channels();
    let (_, package, pool_file) = own_pool(&root, &[contribution("A", vec![four[0].clone()])]);
    if dirty_binary(&package, &pool_file) {
        std::fs::remove_dir_all(&root).unwrap();
        return;
    }
    let outcome = root.join("3L-pbatch-0/outcome-1");
    std::fs::create_dir_all(&outcome).unwrap();
    let error = PBatchError {
        schema: P_BATCH_ERROR_SCHEMA.to_owned(),
        contribution: "c".repeat(64),
        reason: PBatchErrorReason::Resource,
        rhs: PBatchErrorRhs {
            tag: "ctx\x1fchannel 0".to_owned(),
            rhs_digest: "d".repeat(64),
        },
        kind: "BudgetExceeded".to_owned(),
        text: "a resource stop".to_owned(),
        reproduce: String::new(),
        bound_gib: None,
        chunk_keys: None,
        node_class: None,
        runner: "a".repeat(40),
        runner_sha256: "a".repeat(64),
    };
    std::fs::write(
        outcome.join(ERROR_FILE),
        serde_json::to_string_pretty(&error).unwrap() + "\n",
    )
    .unwrap();
    let (code, _, stderr) = cli_with(
        &[
            "run",
            &package.display().to_string(),
            &pool_file.display().to_string(),
        ],
        &[],
    );
    assert_eq!(code, Some(6), "{stderr}");
    assert!(stderr.contains("integrity"), "{stderr}");
    assert!(!root.join("3L-pbatch-0/outcome-2").exists());
    assert!(spool_entries(&root).is_empty());
    std::fs::remove_dir_all(&root).unwrap();
}

/// Review N7: `runner_sha256` is the running program's, whatever argv[0] names (here another file).
#[test]
fn the_runner_hash_is_the_running_programs_whatever_argv0_names() {
    use std::os::unix::process::CommandExt;
    let root = scratch("argv0");
    let four = four_channels();
    let (_, package, pool_file) = own_pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustred"))
        .arg0("/bin/sh")
        .args(["p-batch", "plan"])
        .arg(&package)
        .arg(&pool_file)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed: Vec<serde_json::Value> = serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<serde_json::Value>()
        .collect::<Result<_, _>>()
        .unwrap();
    let own = rustred::propagator::relation_entries::sha256_hex(
        &std::fs::read(env!("CARGO_BIN_EXE_rustred")).unwrap(),
    );
    assert_eq!(printed.last().unwrap()["runner_sha256"], own);
    std::fs::remove_dir_all(&root).unwrap();
}

/// FORMAT_GATE2 "RERUNS": an entry keeps the figures of the call that produced it. Here call 0 (A's two right-hand
/// sides) runs, then one entry is removed (it is reduced again by a rerun of call 0) and the other loses its `.s` (as if
/// its process had died between `.r` and `.s`): the assembling run's rerun of call 0 reduces only the missing one; the
/// other keeps unknown figures (members 0) instead of the rerun's.
#[test]
fn an_entry_keeps_the_figures_of_the_call_that_produced_it() {
    let root = scratch("rerun-figures");
    let four = four_channels();
    let contributions = [contribution("A", vec![four[0].clone(), four[1].clone()])];
    let (_, package, pool_file) = own_pool(&root, &contributions);
    if dirty_binary(&package, &pool_file) {
        std::fs::remove_dir_all(&root).unwrap();
        return;
    }
    let (package_arg, pool_arg) = (
        package.display().to_string(),
        pool_file.display().to_string(),
    );
    let (code, _, stderr) = cli_with(&["run", &package_arg, &pool_arg, "--calls", "0"], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    let mut results: Vec<PathBuf> = spool_entries(&root)
        .into_iter()
        .filter(|path| path.extension().is_some_and(|e| e == "r"))
        .collect();
    results.sort();
    assert_eq!(results.len(), 2);
    let (rerun, kept) = (&results[0], &results[1]);
    std::fs::remove_file(rerun).unwrap();
    std::fs::remove_file(rerun.with_extension("s")).unwrap();
    std::fs::remove_file(kept.with_extension("s")).unwrap();
    let (code, _, stderr) = cli_with(&["run", &package_arg, &pool_arg], &[]);
    assert_eq!(code, Some(0), "{stderr}");
    let stats =
        batch_read_stats(&root.join(format!("3L-pbatch-0/outcome-1/{STATS_FILE}"))).unwrap();
    let digest = |path: &PathBuf| path.file_stem().unwrap().to_string_lossy().into_owned();
    let of = |path: &PathBuf| {
        stats
            .rhs
            .iter()
            .find(|rhs| rhs.rhs_digest == digest(path))
            .unwrap()
            .clone()
    };
    assert_eq!(of(kept).members, 0, "unknown, not the rerun's figures");
    assert_eq!(of(kept).union_keys, 0);
    assert_eq!(
        of(rerun).members,
        1,
        "the rerun reduced one right-hand side"
    );
    assert_eq!(stats.calls.len(), 1);
    std::fs::remove_dir_all(&root).unwrap();
}

/// Review R4-N1 and C L5: a RUSTRED_* variable whose value is not UTF-8 does not stop the run (it was a panic, exit 101,
/// after each call's reduction): the run writes its results and the call's `environment` leaves that variable out but
/// keeps the others; and under --memory-gb no "chunking stays off" line is printed although RUSTRED_P_CHUNK_* are set.
#[test]
fn a_non_utf8_switch_value_does_not_stop_the_run() {
    use std::os::unix::ffi::OsStrExt;
    let root = scratch("non-utf8");
    let four = four_channels();
    let contributions = [contribution("A", vec![four[0].clone()])];
    let (_, package, pool_file) = own_pool(&root, &contributions);
    if dirty_binary(&package, &pool_file) {
        std::fs::remove_dir_all(&root).unwrap();
        return;
    }
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustred"))
        .args(["p-batch", "run"])
        .arg(&package)
        .arg(&pool_file)
        .args(["--memory-gb", "48"])
        .env(
            "RUSTRED_PBATCH_TEST_BYTES",
            std::ffi::OsStr::from_bytes(b"\xff\xfe"),
        )
        .env("RUSTRED_PBATCH_TEST_SWITCH", "on")
        .env("RUSTRED_P_CHUNK_ISOLATE", "off")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("chunking stays off"), "{stderr}");
    let stats =
        batch_read_stats(&root.join(format!("3L-pbatch-0/outcome-1/{STATS_FILE}"))).unwrap();
    let environment = &stats.calls[0].environment;
    assert_eq!(
        environment
            .get("RUSTRED_PBATCH_TEST_SWITCH")
            .map(String::as_str),
        Some("on")
    );
    assert!(!environment.contains_key("RUSTRED_PBATCH_TEST_BYTES"));
    std::fs::remove_dir_all(&root).unwrap();
}

/// Review R4-N2: a malformed engine switch refuses `plan` and `run` before anything is written (exit 6), instead of
/// giving every right-hand side a permanent deterministic refusal.
#[test]
fn a_malformed_engine_switch_refuses_plan_and_run_before_any_write() {
    let root = scratch("bad-switch");
    let four = four_channels();
    let (_, package, pool_file) = own_pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let (package_arg, pool_arg) = (
        package.display().to_string(),
        pool_file.display().to_string(),
    );
    for action in ["plan", "run"] {
        let (code, stdout, stderr) = cli_with(
            &[action, &package_arg, &pool_arg],
            &[("RUSTRED_P_SORTED_MERGE", "not-a-mode")],
        );
        assert_eq!(code, Some(6), "{action}: {stderr}");
        assert!(stderr.contains("malformed engine switch"), "{stderr}");
        assert!(stdout.is_empty(), "{action}");
    }
    assert!(spool_entries(&root).is_empty());
    assert!(!root.join("3L-pbatch-0/outcome-1").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

/// Review R4-N3: the spool writer says whether THIS process linked the entry; a second writer of the same entry is told
/// it did not (and so writes no `.s`: the entry keeps the figures of the process that wrote it).
#[test]
fn only_the_process_that_links_an_entry_writes_its_figures() {
    use rustred::propagator::batch::PBatchRhsResult;
    let root = scratch("linked");
    let options = options(&root);
    let result = PBatchRhsResult {
        tag: String::new(),
        rhs_digest: "e".repeat(64),
        terms: Vec::new(),
        guards: Vec::new(),
        outside: Vec::new(),
        split: false,
    };
    let directory = root.join("rhs");
    std::fs::create_dir_all(&directory).unwrap();
    let first = library()
        .batch_write_spool(&directory, &result, PBatchRoute::Alone, None, 0, &options)
        .unwrap();
    let second = library()
        .batch_write_spool(&directory, &result, PBatchRoute::Alone, None, 0, &options)
        .unwrap();
    assert!(first, "the first writer links the entry");
    assert!(!second, "the second writer finds it there");
    std::fs::remove_dir_all(&root).unwrap();
}

/// Batch 5 (Tier A): a package WITHOUT `p-content.json` runs route (B) on the content digest computed from its files.
/// The same package written twice, once with its manifest and once without: the computed digest is the manifest's (the
/// definition of `rustred p-content`, version 1); `content_digest()` stays `None` without the manifest (so the sweep's
/// row keeping is unchanged); contributions, the plan and every result.rpb are byte-identical on both; `require` still
/// refuses the package without the manifest; a library not loaded from a package has no computed digest.
#[test]
fn a_package_without_its_content_manifest_runs_route_b_on_the_computed_digest() {
    use rustred_app::propagator::{
        P_CONTENT_FILE, PContentCheck, PLibraryOptions, PLibrarySource, load_p_library,
        load_p_library_checked, write_p_library,
    };
    let root = scratch("computed-content");
    let options_load = PLibraryOptions {
        verify_descent: false,
    };
    let (with, without) = (root.join("with"), root.join("without"));
    write_p_library(super::basis::assembled_three(), &with).unwrap();
    write_p_library(super::basis::assembled_three(), &without).unwrap();
    std::fs::remove_file(without.join(P_CONTENT_FILE)).unwrap();
    let with_library =
        load_p_library(PLibrarySource::Directory(with.clone()), &options_load).unwrap();
    let without_library =
        load_p_library(PLibrarySource::Directory(without.clone()), &options_load).unwrap();
    let recorded = with_library.content_digest().unwrap().digest.clone();
    // The manifest's package needs no computation; the other has no recorded digest and computes the same one.
    assert!(with_library.computed_content_digest().is_none());
    assert!(without_library.content_digest().is_none());
    assert_eq!(
        without_library.computed_content_digest(),
        Some(Ok(recorded.as_str()))
    );
    assert_eq!(without_library.batch_content().unwrap(), recorded);
    assert_eq!(with_library.batch_content().unwrap(), recorded);
    // `require` still refuses the package without its manifest; `present` loads it and computes the digest.
    assert!(
        load_p_library_checked(
            PLibrarySource::Directory(without.clone()),
            &options_load,
            PContentCheck::Required
        )
        .is_err()
    );
    let present = load_p_library_checked(
        PLibrarySource::Directory(without.clone()),
        &options_load,
        PContentCheck::WhenPresent,
    )
    .unwrap();
    assert_eq!(present.batch_content().unwrap(), recorded);
    // A library not loaded from a package (the shared test instance) still has none: route (B) refuses it.
    assert!(
        super::basis::mapped_three()
            .computed_content_digest()
            .is_none()
    );
    assert!(super::basis::mapped_three().batch_content().is_err());
    // Route (B) on both packages: byte-identical contributions, plans and results.
    let four = four_channels();
    let contributions = [
        contribution("A", vec![four[0].clone(), four[1].clone()]),
        contribution("B", vec![four[2].clone(), four[1].clone()]),
    ];
    let mut results = Vec::new();
    for (name, library) in [("with", &with_library), ("without", &without_library)] {
        let side = root.join(format!("runs-{name}"));
        let mut members = Vec::new();
        for (index, contribution) in contributions.iter().enumerate() {
            let directory = side.join(format!("3L-pbatch-{index}"));
            std::fs::create_dir_all(&directory).unwrap();
            let digest = library
                .batch_write_contribution(contribution, &directory)
                .unwrap();
            members.push(PBatchPoolMember {
                directory: format!("3L-pbatch-{index}"),
                digest,
            });
        }
        members.sort_by(|a, b| a.digest.cmp(&b.digest));
        let pool = PBatchPool {
            schema: P_BATCH_POOL_SCHEMA.to_owned(),
            level: 3,
            library: PBatchPoolLibrary {
                identity: library.identity(),
                content_digest: library.batch_content().unwrap(),
            },
            contributions: members,
            work: side.join("spool").display().to_string(),
        };
        let run_options = options(&side);
        let plan = library.batch_plan(&pool, &side, &run_options).unwrap();
        let report = library.batch_run(&plan, None, &run_options).unwrap();
        assert_eq!(report.results.len(), 2, "{name}");
        assert!(report.refused.is_empty(), "{name}");
        let files: Vec<(Vec<u8>, Vec<u8>)> = (0..2)
            .map(|index| {
                let directory = side.join(format!("3L-pbatch-{index}"));
                (
                    std::fs::read(directory.join(CONTRIBUTION_FILE)).unwrap(),
                    std::fs::read(directory.join("outcome-1").join(RESULT_FILE)).unwrap(),
                )
            })
            .collect();
        results.push((plan.calls.clone(), files));
    }
    assert_eq!(results[0].0, results[1].0, "the same calls");
    assert_eq!(
        results[0].1, results[1].1,
        "byte-identical contributions and results"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// Batch 5 PB-5 (R4-N11): input errors exit 2 with an empty stdout before anything is loaded: an argument that is not
/// UTF-8 (it used to end the options silently, so the `--calls 0` after it was dropped and the job assembled), an option
/// of `run` given to `plan`, any option given to `check`, a missing pool.json (was exit 6) or package directory (was 1),
/// and a subnormal `--memory-gb` (above 0, was a 1-byte bound).
#[test]
fn misplaced_or_unreadable_arguments_and_missing_inputs_exit_2() {
    use std::os::unix::ffi::OsStringExt;
    let root = scratch("pb5");
    let four = four_channels();
    let (_, package, pool_file) = own_pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let (package_arg, pool_arg) = (
        package.display().to_string(),
        pool_file.display().to_string(),
    );
    let contribution_dir = root.join("3L-pbatch-0").display().to_string();
    let missing_pool = root.join("no-pool.json").display().to_string();
    let missing_package = root.join("no-package").display().to_string();
    let cases: Vec<Vec<&str>> = vec![
        vec!["plan", &package_arg, &pool_arg, "--calls", "0"],
        vec!["plan", &package_arg, &pool_arg, "--memory-gb", "48"],
        vec![
            "plan",
            &package_arg,
            &pool_arg,
            "--node-class",
            "itphlies-64",
        ],
        vec!["plan", &package_arg, &pool_arg, "--spill-dir", "/tmp"],
        vec!["check", &package_arg, &contribution_dir, "--max-rhs", "2"],
        vec!["plan", &package_arg, &missing_pool],
        vec!["run", &package_arg, &missing_pool, "--calls", "0"],
        vec!["check", &package_arg, &missing_package],
        vec!["run", &package_arg, &pool_arg, "--memory-gb", "1e-320"],
    ];
    for case in &cases {
        let (code, stdout, stderr) = cli_with(case, &[]);
        assert_eq!(code, Some(2), "{case:?}: {stderr}");
        assert!(stdout.is_empty(), "{case:?}");
    }
    // A word that is not UTF-8 among the options.
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustred"))
        .args(["p-batch", "run", &package_arg, &pool_arg])
        .arg(std::ffi::OsString::from_vec(b"\xff".to_vec()))
        .args(["--calls", "0"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    assert!(!root.join("spool").exists(), "nothing was written");
    std::fs::remove_dir_all(&root).unwrap();
}

/// The ELF interpreter (PT_INTERP) of a 64-bit little-endian executable, if it has one.
fn elf_interpreter(path: &Path) -> Option<PathBuf> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.get(..6)? != b"\x7fELF\x02\x01" {
        return None;
    }
    let word = |at: usize, n: usize| -> Option<u64> {
        let mut value = 0u64;
        for (i, byte) in bytes.get(at..at + n)?.iter().enumerate() {
            value |= u64::from(*byte) << (8 * i);
        }
        Some(value)
    };
    let (phoff, phentsize, phnum) = (
        word(0x20, 8)? as usize,
        word(0x36, 2)? as usize,
        word(0x38, 2)?,
    );
    for index in 0..phnum as usize {
        let header = phoff + index * phentsize;
        if word(header, 4)? == 3 {
            let (offset, size) = (
                word(header + 8, 8)? as usize,
                word(header + 32, 8)? as usize,
            );
            let name = bytes.get(offset..offset + size)?;
            let name = name.strip_suffix(b"\0").unwrap_or(name);
            return Some(PathBuf::from(std::str::from_utf8(name).ok()?));
        }
    }
    None
}

/// Batch 5 PB-8 (R4-N9, R4-N17): started through its dynamic loader with `--argv0` naming ANOTHER file, the runner
/// still hashes the program that runs (the mapping of its own code), not the file argv[0] names.
#[test]
fn started_through_the_loader_the_runner_hashes_the_mapped_program_whatever_argv0_names() {
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_rustred"));
    let Some(loader) = elf_interpreter(&binary).filter(|loader| loader.is_file()) else {
        eprintln!("p-batch loader test skipped: the binary has no usable ELF interpreter");
        return;
    };
    let root = scratch("pb8");
    let four = four_channels();
    let (_, package, pool_file) = own_pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let output = std::process::Command::new(&loader)
        .args(["--argv0", "/bin/sh"])
        .arg(&binary)
        .args(["p-batch", "plan"])
        .arg(&package)
        .arg(&pool_file)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.code() != Some(0) && stderr.contains("argv0") {
        eprintln!("p-batch loader test skipped: this loader has no --argv0 ({stderr})");
        std::fs::remove_dir_all(&root).unwrap();
        return;
    }
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let printed: Vec<serde_json::Value> = serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<serde_json::Value>()
        .collect::<Result<_, _>>()
        .unwrap();
    let own = rustred::propagator::relation_entries::sha256_hex(&std::fs::read(&binary).unwrap());
    assert_eq!(printed.last().unwrap()["runner_sha256"], own);
    std::fs::remove_dir_all(&root).unwrap();
}

/// Batch 5 PB-9 (R-N15b): a RELATIVE `work` in pool.json is pool.json's directory's (as its contributions are), whatever
/// the runner's current directory: a `--calls` run started elsewhere writes its spool entries beside pool.json.
#[test]
fn a_relative_work_of_pool_json_is_beside_pool_json() {
    let root = scratch("pb9");
    let four = four_channels();
    let (_, package, pool_file) = own_pool(&root, &[contribution("A", vec![four[0].clone()])]);
    if dirty_binary(&package, &pool_file) {
        std::fs::remove_dir_all(&root).unwrap();
        return;
    }
    let mut pool = rustred::propagator::batch::batch_read_pool(&pool_file).unwrap();
    pool.work = "spool-rel".to_owned();
    std::fs::remove_file(&pool_file).unwrap(); // pool.json is written once
    batch_write_pool(&pool_file, &pool).unwrap();
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rustred"))
        .current_dir(&elsewhere)
        .args(["p-batch", "run"])
        .arg(&package)
        .arg(&pool_file)
        .args(["--calls", "0"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        root.join("spool-rel").is_dir(),
        "the spool is beside pool.json"
    );
    assert!(
        !elsewhere.join("spool-rel").exists(),
        "not in the current directory"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// Batch 5 PB-1 (X.L9, R4-N14): a LIBRARY caller of `batch_run` (vakint's runner, tests) whose chunking is not Sorted
/// (here ChunkOrder, the environment's default) is refused before anything is run or written: a split result must
/// never carry plan-dependent guards.
#[test]
fn a_library_caller_with_chunk_order_guards_is_refused_before_any_write() {
    use rustred::propagator::batch_run::batch_is_refusal_stop;
    use rustred::propagator::chunking::{PChunkGuards, PChunking};
    let root = scratch("pb1-guards");
    let four = four_channels();
    let (library, _, pool_file) = own_pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let pool = rustred::propagator::batch::batch_read_pool(&pool_file).unwrap();
    let options = options(&root);
    let plan = library.batch_plan(&pool, &root, &options).unwrap();
    library.set_chunking(Some(PChunking {
        max_keys: 2,
        guards: PChunkGuards::ChunkOrder,
        isolate: false,
        ..PChunking::with_bound_gib(48.0)
    }));
    let Err(error) = library.batch_run(&plan, None, &options) else {
        panic!("a run with ChunkOrder guards was not refused");
    };
    library.set_chunking(None);
    assert!(batch_is_refusal_stop(&error), "{error}");
    assert!(error.to_string().contains("Sorted"), "{error}");
    assert!(spool_entries(&root).is_empty());
    assert!(!root.join("3L-pbatch-0/outcome-1").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

/// The child of [`a_library_caller_under_a_malformed_engine_switch_is_refused_at_planning`] (runs only there, with
/// PBATCH_PB1_CHILD set and the malformed switch in its own environment).
#[test]
#[ignore = "run by its parent test in a child process"]
fn pb1_child_plans_under_a_malformed_switch() {
    use rustred::propagator::batch_run::batch_is_refusal_stop;
    let Some(root) = std::env::var_os("PBATCH_PB1_CHILD") else {
        return;
    };
    let root = PathBuf::from(root);
    let pool_file = root.join("pool.json");
    let library = rustred_app::propagator::load_p_library(
        rustred_app::propagator::PLibrarySource::Directory(root.join("p-library")),
        &rustred_app::propagator::PLibraryOptions {
            verify_descent: false,
        },
    )
    .unwrap();
    let pool = rustred::propagator::batch::batch_read_pool(&pool_file).unwrap();
    let Err(error) = library.batch_plan(&pool, &root, &options(&root)) else {
        panic!("planned under a malformed engine switch");
    };
    assert!(batch_is_refusal_stop(&error), "{error}");
    assert!(
        error.to_string().contains("malformed engine switch"),
        "{error}"
    );
}

/// Batch 5 PB-1: `batch_plan` itself (not only the CLI, F2) refuses a malformed engine switch, for every library
/// caller. Run in a child process (the switch is read from the process environment).
#[test]
fn a_library_caller_under_a_malformed_engine_switch_is_refused_at_planning() {
    let root = scratch("pb1-switch");
    let four = four_channels();
    own_pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "batch_run::pb1_child_plans_under_a_malformed_switch",
            "--exact",
            "--ignored",
            "--test-threads",
            "1",
        ])
        .env("PBATCH_PB1_CHILD", &root)
        .env("RUSTRED_P_SORTED_MERGE", "not-a-mode")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("1 passed"), "the child test ran: {stdout}");
    assert!(spool_entries(&root).is_empty());
    std::fs::remove_dir_all(&root).unwrap();
}

/// Batch 5 PB-11 (R-N8): an outcome directory is `outcome-<k>` with k in plain decimal. `outcome-+1` or `outcome-01`
/// (which named outcome 1 a second time) is an integrity fault for the runner and for `check` (exit 1); other names,
/// temporary files among them, are not outcomes.
#[test]
fn outcome_names_are_plain_decimal_or_an_integrity_fault() {
    use rustred::propagator::batch_run::{
        batch_is_integrity_stop, batch_outcome_index, batch_outcomes,
    };
    assert_eq!(batch_outcome_index("outcome-1"), Some(Ok(1)));
    assert_eq!(batch_outcome_index("outcome-0"), Some(Ok(0)));
    assert_eq!(
        batch_outcome_index("outcome-18446744073709551615"),
        Some(Ok(u64::MAX))
    );
    for name in [
        "outcome-01",
        "outcome-+1",
        "outcome-00",
        "outcome-18446744073709551616",
    ] {
        assert!(matches!(batch_outcome_index(name), Some(Err(_))), "{name}");
    }
    for name in [
        "outcome-",
        "outcome-1.tmp.7.0",
        "outcome-x",
        "contribution.rpb",
        "outcome--1",
    ] {
        assert_eq!(batch_outcome_index(name), None, "{name}");
    }
    let root = scratch("pb11");
    let four = four_channels();
    let (_, package, _) = own_pool(&root, &[contribution("A", vec![four[0].clone()])]);
    let contribution_dir = root.join("3L-pbatch-0");
    std::fs::create_dir(contribution_dir.join("outcome-1")).unwrap();
    std::fs::write(contribution_dir.join("outcome-1.tmp.7.0"), b"").unwrap();
    assert_eq!(batch_outcomes(&contribution_dir).unwrap().len(), 1);
    std::fs::create_dir(contribution_dir.join("outcome-01")).unwrap();
    let error = batch_outcomes(&contribution_dir).unwrap_err();
    assert!(batch_is_integrity_stop(&error), "{error}");
    let (code, _, stderr) = cli_with(
        &[
            "check",
            &package.display().to_string(),
            &contribution_dir.display().to_string(),
        ],
        &[],
    );
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("outcome-01"), "{stderr}");
    std::fs::remove_dir_all(&root).unwrap();
}

/// Batch 5 PB-12 (R-N9): bytes after the end of the zlib stream, inside the body length a file declares, are refused
/// (they left the content and the digest unchanged, so they were read as the same file).
#[test]
fn bytes_after_the_compressed_body_inside_its_declared_length_are_refused() {
    let root = scratch("pb12");
    let four = four_channels();
    let directory = root.join("3L-pbatch-0");
    std::fs::create_dir_all(&directory).unwrap();
    library()
        .batch_write_contribution(&contribution("A", vec![four[0].clone()]), &directory)
        .unwrap();
    let path = directory.join(CONTRIBUTION_FILE);
    assert!(library().batch_read_contribution(&path).is_ok());
    let bytes = std::fs::read(&path).unwrap();
    let marker = bytes.windows(6).position(|w| w == b"\nbody ").unwrap() + 1;
    let line_end = marker + bytes[marker..].iter().position(|&b| b == b'\n').unwrap();
    let length: usize = std::str::from_utf8(&bytes[marker + 5..line_end])
        .unwrap()
        .parse()
        .unwrap();
    let body_end = line_end + 1 + length;
    let mut patched = bytes[..marker].to_vec();
    patched.extend_from_slice(format!("body {}\n", length + 3).as_bytes());
    patched.extend_from_slice(&bytes[line_end + 1..body_end]);
    patched.extend_from_slice(b"XYZ");
    patched.extend_from_slice(&bytes[body_end..]);
    std::fs::write(&path, &patched).unwrap();
    let error = library().batch_read_contribution(&path).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("after the end of the compressed body"),
        "{error}"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// Batch 5 Tier A (fit-first) through the CLI: under `--memory-gb` a call that fits runs UNSPLIT (result.rpb byte-identical
/// to a run without `--memory-gb`, split=0); `--chunk-keys 2` cuts it (split=1, a cut, the same terms, guards a superset);
/// `--chunk-keys` is refused without `--memory-gb`, at 0, and by `plan`.
#[test]
fn under_a_bound_a_call_that_fits_runs_unsplit_and_chunk_keys_forces_the_split() {
    let four = four_channels();
    let contributions = [contribution("A", vec![four[0].clone(), four[1].clone()])];
    let probe = scratch("fit-first-probe");
    let (_, probe_package, probe_pool) = own_pool(&probe, &contributions);
    for case in [
        vec!["run", "x", "y", "--chunk-keys", "4"],
        vec!["run", "x", "y", "--memory-gb", "48", "--chunk-keys", "0"],
        vec!["plan", "x", "y", "--chunk-keys", "4"],
    ] {
        let (code, stdout, stderr) = cli_with(&case, &[]);
        assert_eq!(code, Some(2), "{case:?}: {stderr}");
        assert!(stdout.is_empty());
    }
    if dirty_binary(&probe_package, &probe_pool) {
        std::fs::remove_dir_all(&probe).unwrap();
        return;
    }
    std::fs::remove_dir_all(&probe).unwrap();
    let mut outputs = Vec::new();
    for (name, flags) in [
        ("fit-unbounded", vec![]),
        ("fit-bounded", vec!["--memory-gb", "48"]),
        ("fit-forced", vec!["--memory-gb", "48", "--chunk-keys", "2"]),
    ] {
        let root = scratch(name);
        let (library, package, pool_file) = own_pool(&root, &contributions);
        let mut arguments = vec![
            "run".to_owned(),
            package.display().to_string(),
            pool_file.display().to_string(),
        ];
        arguments.extend(flags.iter().map(|flag| (*flag).to_owned()));
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        let (code, _, stderr) = cli_with(&arguments, &[]);
        assert_eq!(code, Some(0), "{name}: {stderr}");
        let outcome = root.join("3L-pbatch-0").join("outcome-1");
        let bytes = std::fs::read(outcome.join(RESULT_FILE)).unwrap();
        let (result, _) = library
            .batch_read_result(&outcome.join(RESULT_FILE))
            .unwrap();
        let stats = batch_read_stats(&outcome.join(STATS_FILE)).unwrap();
        outputs.push((name, bytes, result, stats));
        std::fs::remove_dir_all(&root).unwrap();
    }
    let (_, unbounded, unbounded_result, _) = &outputs[0];
    let (_, bounded, _, bounded_stats) = &outputs[1];
    assert_eq!(
        bounded, unbounded,
        "a call that fits the bound runs unsplit: the unbounded bytes"
    );
    assert!(bounded_stats.rhs.iter().all(|rhs| rhs.cut.is_none()));
    assert!(bounded_stats.calls.iter().all(|call| !call.split));
    let (_, _, forced_result, forced_stats) = &outputs[2];
    assert!(
        forced_stats.calls.iter().any(|call| call.split),
        "--chunk-keys 2 cuts the call"
    );
    for (forced, unsplit) in forced_result.rhs.iter().zip(&unbounded_result.rhs) {
        assert_eq!(forced.terms, unsplit.terms, "{}", unsplit.tag);
        assert!(
            unsplit
                .guards
                .iter()
                .all(|guard| forced.guards.contains(guard))
        );
    }
}

/// Batch 5 Tier A (fit-first) in process: a whole call that does NOT fit (a bound hit simulated above 2 keys by chunk1's
/// test trip, i.e. a small B) is halved from the whole call until its parts fit: stopped chunks are reported, the result
/// is split, its terms are the unsplit call's.
#[test]
fn a_whole_call_that_does_not_fit_is_halved_until_its_parts_fit() {
    use rustred::propagator::chunking::{PChunkGuards, PChunking, last_report};
    let root = scratch("fit-first-halving");
    let four = four_channels();
    let contributions = [contribution("A", vec![four[0].clone()])];
    let (library, _, pool_file) = own_pool(&root, &contributions);
    let pool = rustred::propagator::batch::batch_read_pool(&pool_file).unwrap();
    let options = options(&root);
    let plan = library.batch_plan(&pool, &root, &options).unwrap();
    library.set_chunking(Some(PChunking {
        max_keys: usize::MAX,
        guards: PChunkGuards::Sorted,
        isolate: false,
        test_trip_above_keys: Some(2),
        ..PChunking::with_bound_gib(48.0)
    }));
    let report = library.batch_run(&plan, None, &options).unwrap();
    library.set_chunking(None);
    assert_eq!(report.results.len(), 1);
    let chunks = last_report().expect("a chunk report");
    assert!(
        chunks.stopped >= 1,
        "the whole call was stopped first: {chunks:?}"
    );
    assert!(chunks.is_split(0), "{chunks:?}");
    let outcome = plan.directories[0].join("outcome-1");
    let (result, _) = library
        .batch_read_result(&outcome.join(RESULT_FILE))
        .unwrap();
    // The unsplit reduction by THIS library (own_pool's package; `single` reduces with another test library).
    let alone = library
        .reduce(rustred::propagator::library::PReductionRequest {
            inputs: contributions[0].rhs[0].inputs.clone(),
            ..super::channels::template(modular_sampled())
        })
        .unwrap();
    assert_eq!(result.rhs[0].terms, alone.terms);
    assert!(
        alone
            .nonzero_conditions
            .iter()
            .all(|guard| result.rhs[0].guards.contains(guard))
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// Batch 5 Tier A: `--chunk-keys N` reproduces the fixed split of before batch 5: the CLI's `--memory-gb 48 --chunk-keys 2`
/// gives the reduced content (terms, guards in order, split flags) of an in-process run with `with_bound_gib(48)` capped at 2
/// keys, the code path `--memory-gb` alone took with 4,096 keys (on real data: the gate row's split mode against the landed
/// engine's split run).
#[test]
fn chunk_keys_reproduces_the_fixed_split_bytes() {
    use rustred::propagator::chunking::{PChunkGuards, PChunking};
    let four = four_channels();
    let contributions = [contribution("A", vec![four[0].clone(), four[1].clone()])];
    let cli_root = scratch("chunk-keys-cli");
    let (_, package, pool_file) = own_pool(&cli_root, &contributions);
    if dirty_binary(&package, &pool_file) {
        std::fs::remove_dir_all(&cli_root).unwrap();
        return;
    }
    let (code, _, stderr) = cli_with(
        &[
            "run",
            &package.display().to_string(),
            &pool_file.display().to_string(),
            "--memory-gb",
            "48",
            "--chunk-keys",
            "2",
        ],
        &[],
    );
    assert_eq!(code, Some(0), "{stderr}");
    let root = scratch("chunk-keys-in-process");
    let (library, _, pool_file) = own_pool(&root, &contributions);
    let pool = rustred::propagator::batch::batch_read_pool(&pool_file).unwrap();
    let run_options = options(&root);
    let plan = library.batch_plan(&pool, &root, &run_options).unwrap();
    library.set_chunking(Some(PChunking {
        max_keys: 2,
        guards: PChunkGuards::Sorted,
        ..PChunking::with_bound_gib(48.0)
    }));
    library.batch_run(&plan, None, &run_options).unwrap();
    library.set_chunking(None);
    let (cli_result, _) = library
        .batch_read_result(&cli_root.join("3L-pbatch-0/outcome-1").join(RESULT_FILE))
        .unwrap();
    let (own_result, _) = library
        .batch_read_result(&root.join("3L-pbatch-0/outcome-1").join(RESULT_FILE))
        .unwrap();
    // The runner identity in the headers differs (the CLI binary against the test's options); the reduced content —
    // terms, guards in order, the split flags and the cuts — is the same byte for byte.
    for (a, b) in cli_result.rhs.iter().zip(&own_result.rhs) {
        assert_eq!(a.terms, b.terms, "{}", a.tag);
        assert_eq!(a.guards, b.guards, "{}", a.tag);
        assert_eq!(a.split, b.split, "{}", a.tag);
    }
    std::fs::remove_dir_all(&cli_root).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}
