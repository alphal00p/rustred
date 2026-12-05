//! The route (B) runner (owner: pbatch1, B3 / B4; WS/notes/pbatch1/RUNNER_PLAN.md): a pool of contributions is planned,
//! reduced into the spool and written as one outcome per contribution; every result equals the reductions of its
//! right-hand sides alone; identical right-hand sides are reduced once; a second run resumes from the spool and writes
//! nothing new; a declined call goes one by one; a right-hand side failing alone refuses only its own contribution.
use std::path::{Path, PathBuf};

use rustred::algebra::ExactAlgebraLimits;
use rustred::propagator::batch::{
    CONTRIBUTION_FILE, ERROR_FILE, P_BATCH_POOL_SCHEMA, PBatchArithmetic, PBatchContribution,
    PBatchErrorReason, PBatchOptions, PBatchPool, PBatchPoolLibrary, PBatchPoolMember, PBatchRhs,
    PBatchRoute, RESULT_FILE, STATS_FILE, batch_read_error, batch_read_stats, batch_write_pool,
};
use rustred::propagator::batch_run::{PBatchMode, PBatchRunOptions};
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

/// Writes the contributions under `root` and their pool; returns the pool and each contribution's directory.
fn pool(root: &Path, contributions: &[PBatchContribution]) -> (PBatchPool, Vec<PathBuf>) {
    let mut members = Vec::new();
    let mut directories = Vec::new();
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
        directories.push(directory);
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
    (pool, directories)
}

fn options(root: &Path) -> PBatchRunOptions {
    PBatchRunOptions {
        max_rhs: 16,
        max_keys: None,
        mode: PBatchMode::Across,
        runner: "test-revision".to_owned(),
        runner_sha256: "a".repeat(64),
        work: root.join("spool"),
    }
}

/// Each right-hand side of the result equals its reduction alone (terms, own guards in order).
fn assert_singles(directory: &Path, contribution: &PBatchContribution) {
    let (result, _) = library()
        .batch_read_result(&directory.join("outcome-1").join(RESULT_FILE))
        .unwrap();
    assert_eq!(result.rhs.len(), contribution.rhs.len());
    for (rhs, reduced) in contribution.rhs.iter().zip(&result.rhs) {
        let alone = single(rhs.inputs.clone(), modular_sampled());
        assert_eq!(reduced.tag, rhs.tag);
        assert_eq!(reduced.terms, alone.terms, "{}", rhs.tag);
        assert_eq!(reduced.guards, alone.nonzero_conditions, "{}", rhs.tag);
    }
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
    let (pool, _) = pool(&root, &contributions);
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
    let report = library().batch_run(&plan, None, &options).unwrap();
    assert_eq!(report.results.len(), 3);
    assert!(report.refused.is_empty() && report.waiting.is_empty());
    // The plan orders the pool by digest: map back by the contribution's name.
    for (index, contribution) in plan.contributions.iter().enumerate() {
        assert_singles(&plan.directories[index], contribution);
        let stats =
            batch_read_stats(&plan.directories[index].join("outcome-1").join(STATS_FILE)).unwrap();
        assert_eq!(stats.rhs.len(), contribution.rhs.len());
        assert!(
            !plan.directories[index]
                .join("outcome-1")
                .join(ERROR_FILE)
                .exists()
        );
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
    // Resume: nothing left to plan, nothing new written.
    let again = library().batch_plan(&pool, &root, &options).unwrap();
    assert!(again.calls.is_empty());
    let report = library().batch_run(&again, None, &options).unwrap();
    assert!(report.results.is_empty() && report.refused.is_empty() && report.waiting.is_empty());
    for directory in &plan.directories {
        assert!(!directory.join("outcome-2").exists());
    }
    // Another runner binary has its own spool: it plans every right-hand side again.
    let other = PBatchRunOptions {
        runner_sha256: "b".repeat(64),
        ..options.clone()
    };
    assert_eq!(
        library()
            .batch_plan(&pool, &root, &other)
            .unwrap()
            .rhs
            .len(),
        4
    );
    assert!(
        !library()
            .batch_plan(&pool, &root, &other)
            .unwrap()
            .calls
            .is_empty()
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
    let contributions = vec![contribution("P", pair)];
    let (pool, _) = pool(&root, &contributions);
    let options = options(&root);
    let plan = library().batch_plan(&pool, &root, &options).unwrap();
    assert_eq!(plan.calls.len(), 1);
    let report = library().batch_run(&plan, None, &options).unwrap();
    assert_eq!(report.results.len(), 1);
    assert_eq!(report.calls[0].outcome, "one_by_one:mix_vanishes_at_probes");
    assert_singles(&plan.directories[0], &plan.contributions[0]);
    let stats = batch_read_stats(&plan.directories[0].join("outcome-1").join(STATS_FILE)).unwrap();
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
fn a_right_hand_side_failing_alone_refuses_only_its_contribution() {
    let root = scratch("refused");
    let four = four_channels();
    let two = super::channels::library()
        .presentations()
        .iter()
        .find(|p| p.loops == 2 && matches!(p.kind, PresentationKind::Top { .. }))
        .map(|p| p.id)
        .unwrap();
    // Inputs of two loop counts: MixedDimension when reduced alone (deterministic).
    let mut bad = four[0].clone();
    bad.extend(sums(two)[0].clone());
    let contributions = vec![
        contribution("good", vec![four[0].clone(), four[1].clone()]),
        contribution("bad", vec![four[2].clone(), bad]),
        contribution("other", vec![four[3].clone()]),
    ];
    let (pool, _) = pool(&root, &contributions);
    let options = options(&root);
    let plan = library().batch_plan(&pool, &root, &options).unwrap();
    let report = library().batch_run(&plan, None, &options).unwrap();
    assert_eq!(report.results.len(), 2);
    assert_eq!(report.refused.len(), 1);
    let refused = report.refused[0];
    assert_eq!(plan.contributions[refused].name, "bad");
    let outcome = plan.directories[refused].join("outcome-1");
    assert!(!outcome.join(RESULT_FILE).exists());
    let error = batch_read_error(&outcome.join(ERROR_FILE)).unwrap();
    assert_eq!(error.reason, PBatchErrorReason::Deterministic);
    assert_eq!(error.kind, "MixedDimension");
    assert_eq!(error.contribution, plan.digests[refused]);
    for &index in &report.results {
        assert_singles(&plan.directories[index], &plan.contributions[index]);
    }
    // The deterministic failure is kept: a second run plans nothing and writes nothing new.
    let again = library().batch_plan(&pool, &root, &options).unwrap();
    assert!(again.calls.is_empty());
    let report = library().batch_run(&again, None, &options).unwrap();
    assert!(report.results.is_empty() && report.refused.is_empty() && report.waiting.is_empty());
    assert!(!plan.directories[refused].join("outcome-2").exists());
    assert!(plan.directories[refused].join(CONTRIBUTION_FILE).exists());
    std::fs::remove_dir_all(&root).unwrap();
}
