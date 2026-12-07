//! Batch 6 (memint1): `RUSTRED_P_CANON_DUMP` is complete after a p request
//! without `RUSTRED_P_PHASE_STATS`. Batch 5 (08fd31a3d) gated the whole
//! orbit report behind that switch, and the report is the dump's only
//! flush: a short walk left an empty file, a walk without a move no file.
//! A binary of its own: the dump's path is read once per process, before the
//! first request, so no other test may run a request first. Sampled modular
//! arithmetic: the forward pass ends in `forward_finished()` there (Exact,
//! layered and cross-checked requests never flush the dump; see the commit).

use rustred::algebra::Coefficient;
use rustred::family::IntegralKey;
use rustred::propagator::PresentationId;
use rustred::propagator::library::{PReductionRequest, PUncoveredPolicy};
use rustred::propagator::testing::{
    REFERENCE_FLIPPED, REFERENCE_SHIFTED, REFERENCE_SWAPPED, REFERENCE_TOP,
    one_loop_reference_library,
};
use rustred::reduction::{
    ModularCommon, OrderedSchedulerOptions, OrderedWeightArithmetic, ReductionLimits,
    SampledOptions,
};

#[test]
fn the_canon_dump_is_complete_without_the_phase_stats() {
    let path = std::env::temp_dir().join(format!("rr-canon-dump-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&path);
    // The dump file goes, also when an assertion fails.
    struct Remove(std::path::PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _remove = Remove(path.clone());
    // SAFETY: the only test of this binary, before any request reads them.
    unsafe {
        std::env::set_var("RUSTRED_P_CANON_DUMP", &path);
        std::env::remove_var("RUSTRED_P_PHASE_STATS");
    }
    let library = one_loop_reference_library().unwrap();
    library.set_orbit_canonicalization(true);
    let context = library.coefficient_context();
    let one = context.integer(1);
    // Every routing of the bubble, powers on both sides of the swap, so that
    // keys of the swapped, flipped and shifted routings are moved.
    let mut inputs: Vec<(PresentationId, IntegralKey, Coefficient)> = Vec::new();
    for presentation in [
        REFERENCE_TOP,
        REFERENCE_SWAPPED,
        REFERENCE_FLIPPED,
        REFERENCE_SHIFTED,
    ] {
        for powers in [[1, 2], [2, 1], [1, 3], [3, 2]] {
            let key = IntegralKey::try_new(powers.iter().copied()).unwrap();
            inputs.push((presentation, key, one.clone()));
        }
    }
    let request = PReductionRequest {
        inputs,
        arithmetic: OrderedWeightArithmetic::ModularSampled(
            ModularCommon {
                threads: 1,
                ..Default::default()
            },
            SampledOptions::default(),
        ),
        scheduler: OrderedSchedulerOptions {
            adjoint_tail: false,
            ..Default::default()
        },
        step_cache: None,
        uncovered: PUncoveredPolicy::Reject,
        onto_masters: false,
        limits: ReductionLimits::default(),
        inspector: None,
    };
    library.reduce(request).unwrap();
    let text = std::fs::read_to_string(&path)
        .expect("the dump exists after a request with canonicalisation on");
    assert!(
        !text.is_empty(),
        "the request moved keys: the dump holds them"
    );
    assert!(text.ends_with('\n'), "no torn last record: {text:?}");
    for line in text.lines() {
        assert_eq!(line.split('\t').count(), 5, "a whole record: {line:?}");
    }
}
