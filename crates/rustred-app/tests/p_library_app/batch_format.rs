//! The files of route (B) (owner: pbatch1, B2; WS/notes/pbatch1/FORMAT.md): a contribution and a result round-trip
//! through their writer and reader, are written once, and are refused when a byte, the closing blake3, the library
//! or the outcome directory does not fit; error.json, stats.json and pool.json round-trip.
use std::path::PathBuf;

use rustred::propagator::batch::{
    CONTRIBUTION_FILE, ERROR_FILE, P_BATCH_ERROR_SCHEMA, P_BATCH_POOL_SCHEMA, P_BATCH_STATS_SCHEMA,
    PBatchArithmetic, PBatchContribution, PBatchError, PBatchErrorReason, PBatchErrorRhs,
    PBatchOptions, PBatchPool, PBatchPoolLibrary, PBatchPoolMember, PBatchResult, PBatchRhs,
    PBatchRhsResult, PBatchRoute, PBatchStats, PBatchStatsRhs, RESULT_FILE, STATS_FILE,
    batch_read_error, batch_read_pool, batch_read_stats, batch_write_error, batch_write_pool,
    batch_write_stats,
};
use rustred::propagator::library::{PChannelOutcome, PLibrary, p_inputs_digest};

fn library() -> &'static PLibrary {
    super::basis::mapped_three_with_content()
}

fn scratch(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("p-batch-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn options() -> PBatchOptions {
    PBatchOptions {
        loops: 3,
        arithmetic: PBatchArithmetic::Sampled,
        onto_masters: true,
    }
}

/// The four channels of the R1 tests as one contribution, with tags that need escaping.
fn contribution() -> PBatchContribution {
    PBatchContribution {
        name: "bucket:test 1".to_owned(),
        options: options(),
        rhs: super::channels::four_channels()
            .into_iter()
            .enumerate()
            .map(|(j, inputs)| PBatchRhs {
                tag: format!("context {j}\x1fchannel %{j}\tx"),
                inputs,
            })
            .collect(),
    }
}

#[test]
fn a_contribution_round_trips_and_is_written_once() {
    let contribution = contribution();
    let directory = scratch("contribution");
    let digest = library()
        .batch_write_contribution(&contribution, &directory)
        .unwrap();
    assert_eq!(
        digest,
        library().batch_contribution_digest(&contribution).unwrap()
    );
    let path = directory.join(CONTRIBUTION_FILE);
    let (read, again) = library().batch_read_contribution(&path).unwrap();
    assert_eq!(read, contribution);
    assert_eq!(again, digest);
    // The same contribution under another name: the same digest (the name is not digested), nothing rewritten.
    let bytes = std::fs::read(&path).unwrap();
    let renamed = PBatchContribution {
        name: "another label".to_owned(),
        ..contribution.clone()
    };
    assert_eq!(
        library().batch_contribution_digest(&renamed).unwrap(),
        digest
    );
    assert_eq!(
        library()
            .batch_write_contribution(&renamed, &directory)
            .unwrap(),
        digest
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    // Another contribution in the same directory is refused; other orders and options give other digests.
    let mut fewer = contribution.clone();
    fewer.rhs.pop();
    assert!(
        library()
            .batch_write_contribution(&fewer, &directory)
            .is_err()
    );
    let mut reordered = contribution.clone();
    reordered.rhs.swap(0, 1);
    assert_ne!(
        library().batch_contribution_digest(&reordered).unwrap(),
        digest
    );
    let polynomial = PBatchContribution {
        options: PBatchOptions {
            arithmetic: PBatchArithmetic::Polynomial,
            ..options()
        },
        ..contribution.clone()
    };
    assert_ne!(
        library().batch_contribution_digest(&polynomial).unwrap(),
        digest
    );
    // A library without a content digest refuses route (B).
    assert!(
        super::channels::library()
            .batch_contribution_digest(&contribution)
            .is_err()
    );
    // A changed byte anywhere (header, compressed body, closing blake3) is refused.
    let tampered = scratch("contribution-tampered");
    let body_at = bytes.windows(5).position(|w| w == b"body ").unwrap();
    for at in [20, body_at + 40, bytes.len() - 3] {
        let mut changed = bytes.clone();
        changed[at] ^= 1;
        let file = tampered.join(format!("{at}.rpb"));
        std::fs::write(&file, &changed).unwrap();
        assert!(
            library().batch_read_contribution(&file).is_err(),
            "byte {at}"
        );
    }
    // Two equal tags are refused.
    let mut twice = contribution.clone();
    twice.rhs[1].tag = twice.rhs[0].tag.clone();
    assert!(library().batch_contribution_digest(&twice).is_err());
    std::fs::remove_dir_all(&directory).unwrap();
    std::fs::remove_dir_all(&tampered).unwrap();
}

#[test]
fn rhs_digests_bind_the_options_and_the_inputs() {
    let contribution = contribution();
    let first = &contribution.rhs[0].inputs;
    let digest = library().batch_rhs_digest(&options(), first).unwrap();
    assert_eq!(digest.len(), 64);
    assert_eq!(
        library()
            .batch_rhs_digest(&options(), &first.clone())
            .unwrap(),
        digest
    );
    assert_ne!(
        library()
            .batch_rhs_digest(&options(), &contribution.rhs[1].inputs)
            .unwrap(),
        digest
    );
    let other = PBatchOptions {
        onto_masters: false,
        ..options()
    };
    assert_ne!(library().batch_rhs_digest(&other, first).unwrap(), digest);
    assert_ne!(p_inputs_digest(first).to_hex(), digest);
}

#[test]
fn a_result_round_trips_and_an_outcome_holds_one_file() {
    let contribution = contribution();
    let directory = scratch("result");
    let digest = library()
        .batch_write_contribution(&contribution, &directory)
        .unwrap();
    let channels: Vec<_> = contribution
        .rhs
        .iter()
        .map(|rhs| rhs.inputs.clone())
        .collect();
    let PChannelOutcome::Replayed(replay) = library()
        .try_reduce_channels(
            channels,
            super::channels::template(super::channels::modular_sampled()),
            true,
        )
        .unwrap()
    else {
        panic!("declined");
    };
    let result = PBatchResult {
        contribution: digest.clone(),
        runner: "test-revision".to_owned(),
        runner_sha256: "0".repeat(64),
        rhs: contribution
            .rhs
            .iter()
            .zip(&replay.results)
            .map(|(rhs, reduced)| PBatchRhsResult {
                tag: rhs.tag.clone(),
                rhs_digest: library()
                    .batch_rhs_digest(&contribution.options, &rhs.inputs)
                    .unwrap(),
                terms: reduced.reduction.terms.clone(),
                guards: reduced.reduction.nonzero_conditions.clone(),
                outside: reduced.reduction.outside_certified.clone(),
                split: false,
            })
            .collect(),
    };
    assert!(
        result
            .rhs
            .iter()
            .any(|rhs| !rhs.terms.is_empty() && !rhs.guards.is_empty())
    );
    let first = directory.join("outcome-1");
    std::fs::create_dir_all(&first).unwrap();
    let written = library().batch_write_result(&result, &first).unwrap();
    assert_eq!(written, library().batch_result_digest(&result).unwrap());
    let (read, again) = library()
        .batch_read_result(&first.join(RESULT_FILE))
        .unwrap();
    assert_eq!(read, result);
    assert_eq!(again, written);
    // The terms digest is a function of the terms (the d line is re-checked by the reader).
    let mut changed = result.clone();
    changed.rhs[0].guards.reverse();
    if changed.rhs[0].guards != result.rhs[0].guards {
        assert_ne!(library().batch_result_digest(&changed).unwrap(), written);
    }
    // One outcome per directory: neither a second result nor an error beside it.
    assert!(library().batch_write_result(&result, &first).is_err());
    let error = PBatchError {
        schema: P_BATCH_ERROR_SCHEMA.to_owned(),
        contribution: digest.clone(),
        reason: PBatchErrorReason::Deterministic,
        rhs: PBatchErrorRhs {
            tag: result.rhs[1].tag.clone(),
            rhs_digest: result.rhs[1].rhs_digest.clone(),
        },
        kind: "OutsideBox".to_owned(),
        text: "a key outside the box".to_owned(),
        reproduce: "cargo run ...".to_owned(),
        bound_gib: None,
        chunk_keys: None,
        node_class: None,
        runner: "test-revision".to_owned(),
        runner_sha256: "0".repeat(64),
    };
    assert!(batch_write_error(&first, &error).is_err());
    let second = directory.join("outcome-2");
    std::fs::create_dir_all(&second).unwrap();
    batch_write_error(&second, &error).unwrap();
    assert_eq!(batch_read_error(&second.join(ERROR_FILE)).unwrap(), error);
    assert!(library().batch_write_result(&result, &second).is_err());
    // stats.json, written once.
    let stats = PBatchStats {
        schema: P_BATCH_STATS_SCHEMA.to_owned(),
        pool: "f".repeat(64),
        runner: "test-revision".to_owned(),
        runner_sha256: "0".repeat(64),
        rhs: vec![PBatchStatsRhs {
            tag: result.rhs[0].tag.clone(),
            rhs_digest: result.rhs[0].rhs_digest.clone(),
            input_pairs: 3,
            route: PBatchRoute::OneByOne,
            reason: Some("mix_vanishes_at_probes".to_owned()),
            call: 3,
            members: 1,
            union_keys: 17,
            share: 1.0,
            cut: None,
        }],
        calls: Vec::new(),
    };
    batch_write_stats(&first, &stats).unwrap();
    assert_eq!(batch_read_stats(&first.join(STATS_FILE)).unwrap(), stats);
    assert!(batch_write_stats(&first, &stats).is_err());
    // A result read by another library content is refused.
    assert!(
        super::channels::library()
            .batch_read_result(&first.join(RESULT_FILE))
            .is_err()
    );
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn a_pool_round_trips_and_its_digest_ignores_order() {
    let directory = scratch("pool");
    let member = |digest: &str| PBatchPoolMember {
        directory: format!("3L-pbatch-{}", &digest[..16]),
        digest: digest.to_owned(),
    };
    let (a, b) = ("1".repeat(64), "2".repeat(64));
    let pool = PBatchPool {
        schema: P_BATCH_POOL_SCHEMA.to_owned(),
        level: 3,
        library: PBatchPoolLibrary {
            identity: library().identity(),
            content_digest: library().content_digest().unwrap().digest.clone(),
        },
        contributions: vec![member(&a), member(&b)],
        work: "/tmp/spool".to_owned(),
    };
    let path = directory.join("pool.json");
    batch_write_pool(&path, &pool).unwrap();
    assert_eq!(batch_read_pool(&path).unwrap(), pool);
    let reversed = PBatchPool {
        contributions: vec![member(&b), member(&a)],
        ..pool.clone()
    };
    assert_eq!(reversed.digest(), pool.digest());
    let unsorted = directory.join("unsorted.json");
    batch_write_pool(&unsorted, &reversed).unwrap();
    assert!(batch_read_pool(&unsorted).is_err());
    std::fs::remove_dir_all(&directory).unwrap();
}
