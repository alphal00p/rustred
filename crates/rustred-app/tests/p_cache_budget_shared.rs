//! walk1 (batch-5 WK-5): `RUSTRED_P_CACHE_BUDGET_GB` with ONE multi-thread
//! request (the journaled walk on four scheduler threads, its step memo
//! shared by the workers) on an assembled library whose lanes have kernel
//! memos. Under a budget the shared memo takes nothing new past B/4 (lever
//! B), a sweep that cannot get under B drops its Insertion entries, and the
//! terms must be those of the unbounded request, and of the same request on
//! one thread. Its own test binary: the budget is process-wide.
use rustred::algebra::Coefficient;
use rustred::family::IntegralKey;
use rustred::propagator::PresentationId;
use rustred::propagator::cache_budget;
use rustred::propagator::families::{P_FAMILIES_V1_JSON, PFamiliesFile};
use rustred::propagator::library::{PLibrary, PReductionRequest, PTerm, PUncoveredPolicy};
use rustred::propagator::presentation::Slot;
use rustred::reduction::{
    ModularCommon, OrderedSchedulerOptions, OrderedWeightArithmetic, ReductionLimits,
    SampledOptions,
};
use rustred_app::propagator::assemble::SplitMix;
use rustred_app::propagator::{
    AssembleOptions, AssembledLibrary, CustomOwnerOptions, CustomPayloads, assemble_library,
};

fn assemble(max_loops: u8) -> AssembledLibrary {
    let families: PFamiliesFile = serde_json::from_str(P_FAMILIES_V1_JSON).unwrap();
    assemble_library(
        &families,
        max_loops,
        CustomPayloads::Generate(CustomOwnerOptions::default()),
        &AssembleOptions {
            threads: 4,
            verify_descent: false,
        },
    )
    .unwrap()
}

/// `count` keys on the 2L tops (as p_cache_budget_concurrent.rs): a random
/// subsector of the lines with up to 3 dots, negative powers on the other
/// slots up to a total rank of 8.
fn inputs(
    assembled: &AssembledLibrary,
    seed: u64,
    count: usize,
) -> Vec<(PresentationId, IntegralKey, Coefficient)> {
    let library = &assembled.library;
    let context = library.coefficient_context();
    let tops = assembled.tops_of(2);
    let mut rng = SplitMix::new(seed);
    (0..count)
        .map(|_| {
            let top = tops[rng.below(tops.len() as u64) as usize];
            let p = library.presentation(top);
            let lines: Vec<usize> = (0..p.slots.len())
                .filter(|&s| matches!(p.slots[s], Slot::Line(_)))
                .collect();
            let mut powers = vec![0_i64; p.slots.len()];
            let mut kept = Vec::new();
            for &slot in &lines {
                if rng.below(5) != 0 {
                    powers[slot] = 1;
                    kept.push(slot);
                }
            }
            if kept.is_empty() {
                powers[lines[0]] = 1;
                kept.push(lines[0]);
            }
            for _ in 0..rng.below(4) {
                powers[kept[rng.below(kept.len() as u64) as usize]] += 1;
            }
            let numerators: Vec<usize> = (0..powers.len()).filter(|&s| powers[s] == 0).collect();
            if !numerators.is_empty() {
                for _ in 0..4 + rng.below(5) {
                    powers[numerators[rng.below(numerators.len() as u64) as usize]] -= 1;
                }
            }
            let coefficient = context.integer(1 + rng.below(7) as i64);
            (top, IntegralKey::try_new(powers).unwrap(), coefficient)
        })
        .collect()
}

/// One request of all `inputs` on `threads` scheduler threads (ModularSampled,
/// as the other budget tests).
fn reduce(
    library: &PLibrary,
    inputs: Vec<(PresentationId, IntegralKey, Coefficient)>,
    threads: usize,
) -> Vec<PTerm> {
    let request = PReductionRequest {
        inputs,
        arithmetic: OrderedWeightArithmetic::ModularSampled(
            ModularCommon {
                threads: 1,
                ..Default::default()
            },
            SampledOptions::default(),
        ),
        scheduler: OrderedSchedulerOptions::with_threads(threads),
        step_cache: None,
        uncovered: PUncoveredPolicy::Reject,
        onto_masters: false,
        limits: ReductionLimits::default(),
        inspector: None,
    };
    library.reduce(request).unwrap().terms
}

#[test]
fn a_multi_thread_request_under_a_budget_gives_the_unbounded_terms() {
    let assembled = assemble(2);
    let library = &assembled.library;
    let set = inputs(&assembled, 0x5eed_3000, 600);
    let unbounded = reduce(library, set.clone(), 4);
    assert!(!unbounded.is_empty());
    assert_eq!(
        unbounded,
        reduce(library, set.clone(), 1),
        "4 threads vs 1 thread, unbounded"
    );
    // A zero budget (the shared memo refuses everything), a small one (its
    // share B/4 is reached, sweeps run), and one above the request's needs.
    for budget in [0_u64, 200_000, 50_000_000] {
        cache_budget::set_tuning(Some(0), None);
        cache_budget::set_rearm_floor(Some(0));
        cache_budget::set_budget(Some(budget));
        let before = cache_budget::budget_stats();
        let bounded = reduce(library, set.clone(), 4);
        let after = cache_budget::budget_stats();
        cache_budget::set_budget(None);
        cache_budget::set_rearm_floor(None);
        cache_budget::set_tuning(None, None);
        println!(
            "budget {budget} B: sweeps {} evicted {} pinned skipped {} re-insertions {} shared flushes {} \
             closings {} refused {}",
            after.sweeps - before.sweeps,
            after.evicted_entries - before.evicted_entries,
            after.skipped_pinned - before.skipped_pinned,
            after.reinsertions - before.reinsertions,
            after.shared_flushes - before.shared_flushes,
            after.shared_closings - before.shared_closings,
            after.shared_refused - before.shared_refused,
        );
        assert_eq!(
            bounded, unbounded,
            "budget {budget} B: bounded vs unbounded terms"
        );
        if budget <= 200_000 {
            assert!(
                after.shared_refused > before.shared_refused,
                "budget {budget} B: the shared memo's cap refused nothing"
            );
        }
    }
}
