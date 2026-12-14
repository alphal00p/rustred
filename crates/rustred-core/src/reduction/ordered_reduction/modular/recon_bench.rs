//! replay-recon-opt: reconstruction harness on real five-loop rows (ignored
//! tests, run by hand; test code only).
//!
//! The exact coefficients of a row (`masters.json`, schema
//! `rustred.p-terminal-masters.v1`) are the outputs `f_1(d) .. f_M(d)`. An
//! oracle evaluates them modulo the primes of the lift in place of the trace's
//! replay ([`SampledSource`]'s test hook), and the REAL sampled interpolation
//! (Thiele, S1, T3) and the REAL lift (T2) reconstruct them; Symbolica's
//! `Reconstructor::reconstruct_multiple` runs on the same oracle, with and
//! without the exact denominators as output hints. Every arm is compared, for
//! every function, with the row (exact equality). The harness also audits the
//! denominators (exact factorization over Z: S1's small rational roots) and
//! computes the freezing curves of T3 on the lift's prime stream.
//!
//! ```text
//! RECON_BENCH_ROWS="T270=/path/masters.json,..." RECON_BENCH_OUT=/dir \
//!   [RECON_BENCH_ARMS=thiele,s1,...] [RECON_BENCH_SYMBOLICA=T270,...] \
//!   [RECON_BENCH_SYMBOLICA_ARMS=symbolica,symbolica_rf0,...] [RECON_BENCH_LIGHT=1] \
//!   <lib test binary> recon_bench --ignored --nocapture --test-threads 1
//! ```
//!
//! `RECON_BENCH_SYMBOLICA_ARMS` selects among the Symbolica settings of
//! [`SYM_ARMS`] (default: all); `RECON_BENCH_LIGHT=1` skips the audit and
//! the freezing curves and runs the arms only.
//!
//! One JSON file per row (`<out>/<row>.json`) and one per arm
//! (`<out>/<row>.<arm>.json`).
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{Value, json};
use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
use symbolica::domains::integer::Z;
use symbolica::domains::rational_polynomial::RationalPolynomial;
use symbolica::domains::{Field, Ring};
use symbolica::poly::factor::Factorize;
use symbolica::prelude::{Integer, Rational};

use super::super::dense_table::DenseTable;
use super::super::executor::Executor;
use super::super::field::{self, DenseRational, Fe};
use super::super::lift;
use super::super::replay::ReplayBatch;
use super::super::spill::OpStore;
use super::super::{ModularStatistics, Trace};
use super::{
    FACTOR_COUNTS_TEST, FACTOR_MUTATE_FROM_TEST, FACTOR_REST_TEST, FACTOR_STAGES_TEST,
    FREEZE_LOG_TEST, FREEZE_TEST, KNOWN_TEST, PARTIAL_COUNTS_TEST, RECON_COUNTS_TEST,
    REUSE_SOURCE_COUNTS_TEST, SCALE_COUNTS_TEST, SampledSource, TAYLOR_SOURCE_COUNTS_TEST,
};
use crate::algebra::{Coefficient, CoefficientContext};
use crate::reduction::ordered_reduction::arithmetic::{ModularCommon, SampledOptions};

/// Verification primes lie in `[2^62 + 2^61, ...)` (`lift.rs`).
const VERIFICATION_BASE: u64 = (1 << 62) + (1 << 61);

/// One real row: its exact functions.
struct Row {
    name: String,
    family: String,
    coefficients: Vec<Coefficient>,
    dense: Arc<Vec<DenseRational>>,
}

impl Row {
    /// A row from coefficient texts (tests).
    fn from_texts(name: &str, texts: &[&str], context: &CoefficientContext) -> Self {
        let coefficients: Vec<Coefficient> =
            texts.iter().map(|text| context.coefficient_fixture(text)).collect();
        let dense = coefficients.iter().map(DenseRational::from_coefficient).collect();
        Row {
            name: name.to_owned(),
            family: "test".to_owned(),
            coefficients,
            dense: Arc::new(dense),
        }
    }
}

fn load(name: &str, path: &str, context: &CoefficientContext) -> Row {
    let started = Instant::now();
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let json: Value = serde_json::from_str(&text).expect("masters.json");
    let family = json["family"].as_str().unwrap_or("?").to_owned();
    let mut coefficients = vec![];
    for row in json["rows"].as_array().expect("rows") {
        for term in row["terms"].as_array().expect("terms") {
            let text = term["coefficient"].as_str().expect("a coefficient string");
            coefficients.push(context.coefficient_fixture(text));
        }
    }
    let dense: Vec<DenseRational> = coefficients.iter().map(DenseRational::from_coefficient).collect();
    eprintln!(
        "recon_bench: {name} ({family}): {} functions loaded from {path} in {:.1} s",
        coefficients.len(),
        started.elapsed().as_secs_f64()
    );
    Row {
        name: name.to_owned(),
        family,
        coefficients,
        dense: Arc::new(dense),
    }
}

/// The finite-field oracle of a row: every function at a point modulo a
/// prime, with the oracle calls `(prime, d)` counted per prime and timed.
struct Oracle {
    dense: Arc<Vec<DenseRational>>,
    cache: Mutex<HashMap<u64, Arc<Vec<(Vec<Fe>, Vec<Fe>)>>>>,
    counts: Mutex<BTreeMap<u64, usize>>,
    nanos: AtomicU64,
}

impl Oracle {
    fn new(dense: Arc<Vec<DenseRational>>) -> Self {
        Self {
            dense,
            cache: Mutex::new(HashMap::new()),
            counts: Mutex::new(BTreeMap::new()),
            nanos: AtomicU64::new(0),
        }
    }

    fn reduced(&self, f: &Zp64) -> Arc<Vec<(Vec<Fe>, Vec<Fe>)>> {
        let prime = f.get_prime();
        if let Some(reduced) = self.cache.lock().unwrap().get(&prime) {
            return reduced.clone();
        }
        let reduced: Vec<(Vec<Fe>, Vec<Fe>)> = self
            .dense
            .iter()
            .map(|function| {
                (
                    function.numerator.iter().map(|c| field::reduce(f, c)).collect(),
                    function.denominator.iter().map(|c| field::reduce(f, c)).collect(),
                )
            })
            .collect();
        let reduced = Arc::new(reduced);
        self.cache.lock().unwrap().insert(prime, reduced.clone());
        reduced
    }

    /// The values at one point (`None`: a pole of that function).
    fn values(&self, f: &Zp64, x: Fe) -> Vec<Option<Fe>> {
        self.reduced(f)
            .iter()
            .map(|(numerator, denominator)| {
                let d = field::horner(f, denominator, x);
                (!f.is_zero(&d)).then(|| f.div(&field::horner(f, numerator, x), &d))
            })
            .collect()
    }

    fn count(&self, f: &Zp64, points: usize, started: Instant) {
        *self.counts.lock().unwrap().entry(f.get_prime()).or_default() += points;
        self.nanos
            .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    /// A replay batch of the sampled source.
    fn batch(&self, f: &Zp64, points: &[Fe]) -> ReplayBatch {
        let started = Instant::now();
        let outputs = self.dense.len();
        let width = points.len();
        let mut values = vec![f.zero(); outputs * width];
        let mut good = vec![true; width];
        for (j, &x) in points.iter().enumerate() {
            for (t, value) in self.values(f, x).into_iter().enumerate() {
                match value {
                    Some(value) => values[t * width + j] = value,
                    None => good[j] = false,
                }
            }
        }
        self.count(f, width, started);
        ReplayBatch {
            values,
            good,
            cancel_checks: 0,
        }
    }

    /// `(reconstruction points per prime in order, verification points per
    /// prime in order)`.
    fn split(&self) -> (Vec<(u64, usize)>, Vec<(u64, usize)>) {
        let counts = self.counts.lock().unwrap();
        let (verification, reconstruction): (Vec<_>, Vec<_>) = counts
            .iter()
            .map(|(&p, &n)| (p, n))
            .partition(|(p, _)| *p >= VERIFICATION_BASE);
        (reconstruction, verification)
    }

    fn seconds(&self) -> f64 {
        self.nanos.load(Ordering::Relaxed) as f64 * 1e-9
    }
}

/// A trace without ops: the oracle replaces its replay.
fn empty_trace() -> Trace {
    Trace {
        ops: OpStore::from(Vec::new()),
        constants: vec![],
        polynomials: DenseTable::default(),
        slots: 0,
        terminal_slots: 0,
        phase_starts: vec![],
        window: Default::default(),
    }
}

/// A RustRed arm: the three switches (`None`: unset).
struct Arm {
    name: &'static str,
    known: Option<&'static str>,
    early: Option<&'static str>,
    freeze: Option<&'static str>,
    /// Option B: `RUSTRED_SAMPLED_FACTOR_REST`, the stages run (`None`:
    /// all), and the first stage `mutate` corrupts (`None`: all).
    rest: Option<&'static str>,
    stages: Option<u8>,
    mutate_from: Option<u8>,
}

const fn arm(
    name: &'static str,
    known: Option<&'static str>,
    early: Option<&'static str>,
    freeze: Option<&'static str>,
) -> Arm {
    Arm {
        name,
        known,
        early,
        freeze,
        rest: None,
        stages: None,
        mutate_from: None,
    }
}

const ON: Option<&str> = Some("1");

const ARMS: [Arm; 22] = [
    arm("thiele", None, None, None),
    arm("s1", ON, None, None),
    arm("s1+ev", ON, ON, None),
    arm("s1+ev+freeze", ON, ON, ON),
    arm("ev", None, ON, None),
    arm("s1+ev2", ON, Some("2"), None),
    arm("s1+freeze", ON, None, ON),
    arm("s1+ev+freeze:mutate", ON, ON, Some("mutate")),
    arm("s1+ev:mutate", ON, Some("mutate"), None),
    arm("s1:mutate+ev+freeze", Some("mutate"), ON, ON),
    // Option B: S1 + T2 + T3 with learned denominator factors (B1), partly
    // known denominators (B2) and the reduced normalization (B3).
    Arm {
        rest: ON,
        stages: Some(1),
        ..arm("b1", ON, ON, ON)
    },
    Arm {
        rest: Some("mutate"),
        stages: Some(1),
        ..arm("b1:mutate", ON, ON, ON)
    },
    Arm {
        rest: ON,
        stages: Some(2),
        ..arm("b1+b2", ON, ON, ON)
    },
    Arm {
        rest: Some("mutate"),
        stages: Some(2),
        ..arm("b1+b2:mutate", ON, ON, ON)
    },
    Arm {
        rest: ON,
        stages: Some(3),
        ..arm("b1+b2+b3", ON, ON, ON)
    },
    Arm {
        rest: Some("mutate"),
        stages: Some(3),
        ..arm("b1+b2+b3:mutate", ON, ON, ON)
    },
    // sym-5a9c-b4b5: and frozen scalar denominators (B4); `:mutate4`
    // corrupts B4's values only (B1 to B3 honest).
    Arm {
        rest: ON,
        stages: Some(4),
        ..arm("b1+b2+b3+b4", ON, ON, ON)
    },
    Arm {
        rest: Some("mutate"),
        stages: Some(4),
        ..arm("b1+b2+b3+b4:mutate", ON, ON, ON)
    },
    Arm {
        rest: Some("mutate"),
        stages: Some(4),
        mutate_from: Some(4),
        ..arm("b1+b2+b3+b4:mutate4", ON, ON, ON)
    },
    // and Taylor-shifted dense numerators (B5); `:mutate5` corrupts B5's
    // forms only (B1 to B4 honest).
    Arm {
        rest: ON,
        stages: Some(5),
        ..arm("b1+b2+b3+b4+b5", ON, ON, ON)
    },
    Arm {
        rest: Some("mutate"),
        stages: Some(5),
        ..arm("b1+b2+b3+b4+b5:mutate", ON, ON, ON)
    },
    Arm {
        rest: Some("mutate"),
        stages: Some(5),
        mutate_from: Some(5),
        ..arm("b1+b2+b3+b4+b5:mutate5", ON, ON, ON)
    },
];

fn mismatches(lifted: &[Coefficient], row: &Row) -> usize {
    if lifted.len() != row.coefficients.len() {
        return row.coefficients.len().max(lifted.len());
    }
    lifted
        .iter()
        .zip(&row.coefficients)
        .filter(|(a, b)| a != b)
        .count()
}

fn run_rustred(row: &Row, arm: &Arm, context: &CoefficientContext) -> Value {
    KNOWN_TEST.with(|v| v.set(arm.known));
    FREEZE_TEST.with(|v| v.set(arm.freeze));
    FACTOR_REST_TEST.with(|v| v.set(arm.rest));
    FACTOR_STAGES_TEST.with(|v| v.set(arm.stages));
    FACTOR_MUTATE_FROM_TEST.with(|v| v.set(arm.mutate_from));
    FACTOR_COUNTS_TEST.with(|c| c.set((0, 0)));
    REUSE_SOURCE_COUNTS_TEST.with(|c| c.set((0, 0)));
    TAYLOR_SOURCE_COUNTS_TEST.with(|c| c.set((0, 0)));
    lift::REUSE_COUNTS_TEST.with(|c| c.set(lift::ReuseCounts::default()));
    PARTIAL_COUNTS_TEST.with(|c| c.set((0, 0)));
    SCALE_COUNTS_TEST.with(|c| c.set((0, 0)));
    lift::EARLY_VERIFY_TEST.with(|v| v.set(arm.early));
    RECON_COUNTS_TEST.with(|c| c.set((0, 0, 0)));
    FREEZE_LOG_TEST.with(|log| log.borrow_mut().clear());
    let oracle = Arc::new(Oracle::new(row.dense.clone()));
    let trace = empty_trace();
    let slots: Vec<usize> = (0..row.coefficients.len()).collect();
    let common = ModularCommon {
        threads: 1,
        ..Default::default()
    };
    let mut source = SampledSource::new(
        &trace,
        &slots,
        SampledOptions::default(),
        common.seed,
        None,
        None,
        None,
    );
    let handle = oracle.clone();
    let replay: super::Oracle<'_> = Arc::new(
        move |f: &Zp64, points: &[Fe]| -> Result<ReplayBatch, super::super::replay::ReplayError> {
            Ok(handle.batch(f, points))
        },
    );
    source.oracle = Some(replay);
    let executor = Executor::new(1).expect("an executor");
    let mut statistics = ModularStatistics::default();
    let started = Instant::now();
    let lifted = lift::lift(&mut source, context, &common, &executor, &mut statistics);
    let wall = started.elapsed().as_secs_f64();
    KNOWN_TEST.with(|v| v.set(None));
    FREEZE_TEST.with(|v| v.set(None));
    FACTOR_REST_TEST.with(|v| v.set(None));
    FACTOR_STAGES_TEST.with(|v| v.set(None));
    FACTOR_MUTATE_FROM_TEST.with(|v| v.set(None));
    lift::EARLY_VERIFY_TEST.with(|v| v.set(None));
    let (kept, used, refuted) = RECON_COUNTS_TEST.with(|c| c.replace((0, 0, 0)));
    let (factor_used, factor_refuted) = FACTOR_COUNTS_TEST.with(|c| c.replace((0, 0)));
    let (partial_used, partial_refuted) = PARTIAL_COUNTS_TEST.with(|c| c.replace((0, 0)));
    let (scale_used, scale_refuted) = SCALE_COUNTS_TEST.with(|c| c.replace((0, 0)));
    let (b4_used, b4_refuted) = REUSE_SOURCE_COUNTS_TEST.with(|c| c.replace((0, 0)));
    let (b5_used, b5_refuted) = TAYLOR_SOURCE_COUNTS_TEST.with(|c| c.replace((0, 0)));
    let reuse = lift::REUSE_COUNTS_TEST.with(|c| c.replace(lift::ReuseCounts::default()));
    let log = FREEZE_LOG_TEST.with(|log| std::mem::take(&mut *log.borrow_mut()));
    let (reconstruction, verification) = oracle.split();
    let total: usize = reconstruction.iter().chain(&verification).map(|(_, n)| n).sum();
    let (exact, error) = match &lifted {
        Ok(lifted) => (mismatches(&lifted.coefficients, row) == 0, None),
        Err(e) => (false, Some(e.to_string())),
    };
    let wrong = lifted
        .as_ref()
        .map_or(row.coefficients.len(), |l| mismatches(&l.coefficients, row));
    let result = json!({
        "row": row.name, "arm": arm.name, "engine": "rustred",
        "known": arm.known, "early": arm.early, "freeze": arm.freeze, "factor_rest": arm.rest,
        "factor_stages": arm.stages,
        "exact": exact, "mismatches": wrong, "error": error,
        "oracle_points": total,
        "reconstruction_primes": reconstruction.len(),
        "verification_primes": verification.len(),
        "points_per_reconstruction_prime": reconstruction.iter().map(|(_, n)| n).collect::<Vec<_>>(),
        "points_per_verification_prime": verification.iter().map(|(_, n)| n).collect::<Vec<_>>(),
        "stats": {
            "primes": statistics.primes, "verification_primes": statistics.verification_primes,
            "verification_failures": statistics.verification_failures,
            "unusable_primes": statistics.unusable_primes, "unlucky_images": statistics.unlucky_images,
            "points_first_prime": statistics.points_first_prime, "points_per_prime": statistics.points_per_prime,
            "points_replayed": statistics.points_replayed, "rounds": statistics.rounds,
            "max_numerator_degree": statistics.max_numerator_degree,
            "max_denominator_degree": statistics.max_denominator_degree,
            "max_coefficient_bits": statistics.max_coefficient_bits,
            "interpolation_seconds": statistics.interpolation_seconds,
            "lift_seconds": statistics.lift_seconds,
        },
        "kept_denominators": kept, "frozen_used": used, "frozen_refuted": refuted,
        "factor_used": factor_used, "factor_refuted": factor_refuted,
        "partial_used": partial_used, "partial_refuted": partial_refuted,
        "scale_used": scale_used, "scale_refuted": scale_refuted,
        "freeze_rounds": log.iter().map(|r| json!({
            "primes": r.primes.len(), "max_unfrozen": r.max_unfrozen, "total_unfrozen": r.total_unfrozen,
            "total_coefficients": r.total_coefficients, "frozen_outputs": r.frozen_outputs,
            "frozen_denominators": r.frozen_denominators,
            "lifted_rests": r.lifted_rests, "pending_rests": r.pending_rests,
            "needed": r.needed, "s1_needed": r.s1_needed, "used": r.used, "refuted": r.refuted,
        })).collect::<Vec<_>>(),
        "wall_seconds": wall, "oracle_seconds": oracle.seconds(),
        "reconstruction_seconds": wall - oracle.seconds(),
    });
    // sym-5a9c-b4b5 (a second object: `json!`'s recursion limit).
    let mut result = result;
    for (key, value) in [
        ("mutate_from", json!(arm.mutate_from)),
        ("b4_used", json!(b4_used)),
        ("b4_refuted", json!(b4_refuted)),
        ("reuse_values", json!(reuse.values)),
        ("reuse_verified", json!(reuse.verified)),
        ("reuse_refuted", json!(reuse.refuted)),
        ("b5_used", json!(b5_used)),
        ("b5_refuted", json!(b5_refuted)),
        ("taylor_forms", json!(reuse.forms)),
        ("taylor_expanded", json!(reuse.expanded)),
        ("expanded_verified", json!(reuse.expanded_verified)),
        ("expanded_refuted", json!(reuse.expanded_refuted)),
    ] {
        result[key] = value;
    }
    eprintln!(
        "recon_bench: {} {:<22} exact {} ({} wrong) points {:>6} primes {:>2}+{} (failures {}) kept {} frozen {}/{} recon {:.2} s",
        row.name,
        arm.name,
        exact,
        wrong,
        total,
        reconstruction.len(),
        verification.len(),
        statistics.verification_failures,
        kept,
        refuted,
        used,
        wall - oracle.seconds()
    );
    result
}

/// Symbolica's image primes lie below `2^62`, its verification primes above
/// (`lifting.rs`: `IMAGE_PRIME_START = 2^61`, `VERIFICATION_PRIME_START = 2^62`).
const SYMBOLICA_VERIFICATION_BASE: u64 = 1 << 62;

/// A Symbolica arm: the sample-saving `Reconstructor` settings (vendored `5a9c11487`).
/// The defaults (since `3376c46db`) are `reuse_coefficients`, `reuse_rational_factors`
/// and `reuse_row_support` on, `adaptive_lifting` off, `verification_primes` 1.
struct SymArm {
    name: &'static str,
    reuse_coefficients: bool,
    rational_factors: bool,
    row_support: bool,
    adaptive: bool,
    verification_primes: usize,
    hints: bool,
    /// `Some(cores)`: a `BlackBox::batched` oracle on that many cores
    /// (`Lookahead::Certain`), recording the batch sizes.
    batched: Option<usize>,
}

const fn sym(name: &'static str, rc: bool, rf: bool, row: bool, ad: bool, vp: usize, hints: bool) -> SymArm {
    SymArm {
        name,
        reuse_coefficients: rc,
        rational_factors: rf,
        row_support: row,
        adaptive: ad,
        verification_primes: vp,
        hints,
        batched: None,
    }
}

const SYM_ARMS: [SymArm; 14] = [
    // The prior b79/49b0 call `.reuse_coefficients(true)`: every default.
    sym("symbolica", true, true, true, false, 1, false),
    // The new univariate denominator lift of 3376c46db needs
    // `reuse_coefficients && reuse_rational_factors`: off = 49b0 behaviour.
    sym("symbolica_rf0", true, false, true, false, 1, false),
    sym("symbolica_row0", true, true, false, false, 1, false),
    sym("symbolica_rf0_row0", true, false, false, false, 1, false),
    sym("symbolica_ad1", true, true, true, true, 1, false),
    sym("symbolica_ad1_rf0", true, false, true, true, 1, false),
    sym("symbolica_ad1_row0", true, true, false, true, 1, false),
    sym("symbolica_rc0", false, false, false, false, 1, false),
    sym("symbolica_vp2", true, true, true, false, 2, false),
    sym("symbolica_hints", true, true, true, false, 1, true),
    sym("symbolica_hints_rf0", true, false, true, false, 1, true),
    sym("symbolica_hints_ad1", true, true, true, true, 1, true),
    SymArm { batched: Some(1), ..sym("symbolica_batched", true, true, true, false, 1, false) },
    SymArm { batched: Some(6), ..sym("symbolica_batched_c6", true, true, true, false, 1, false) },
];

/// The peak resident set of this process so far, in KiB (`VmHWM`).
fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
        })
        .unwrap_or(0)
}

/// Symbolica (vendored `5a9c11487`): `RationalPolynomial::reconstruct_multiple` on the
/// same oracle (`Automatic`, i.e. `BalancedZippel` for rational outputs), with
/// the settings of `arm`, with the exact denominators as output hints or not.
fn run_symbolica(row: &Row, arm: &SymArm, context: &CoefficientContext) -> Value {
    use symbolica::poly::reconstruction::{Batch, BlackBox, Lookahead};
    let oracle = Arc::new(Oracle::new(row.dense.clone()));
    let hints = arm.hints;
    let mut reconstructor =
        RationalPolynomial::<_, u16>::reconstructor(&Z, context.variables().clone())
            .reuse_coefficients(arm.reuse_coefficients)
            .reuse_rational_factors(arm.rational_factors)
            .reuse_row_support(arm.row_support)
            .adaptive_lifting(arm.adaptive)
            .verification_primes(arm.verification_primes);
    if let Some(cores) = arm.batched {
        reconstructor = reconstructor.cores(cores).lookahead(Lookahead::Certain);
    }
    let mut hinted = 0;
    if hints {
        for (t, coefficient) in row.coefficients.iter().enumerate() {
            if !coefficient.denominator.is_constant() {
                reconstructor =
                    reconstructor.output_denominator_hint(t, coefficient.denominator.clone(), 1);
                hinted += 1;
            }
        }
    }
    let handle = oracle.clone();
    let batches: Arc<Mutex<Vec<(u64, usize)>>> = Arc::new(Mutex::new(Vec::new()));
    let started = Instant::now();
    let results = if arm.batched.is_some() {
        let log = batches.clone();
        reconstructor.reconstruct_multiple(BlackBox::batched(move |batch: &Batch<'_>| {
            let begun = Instant::now();
            let f = batch.field();
            let values: Vec<Option<Vec<Option<Fe>>>> =
                batch.points().map(|point| Some(handle.values(f, point[0]))).collect();
            handle.count(f, batch.len(), begun);
            log.lock().unwrap().push((batch.prime(), batch.len()));
            values
        }))
    } else {
        reconstructor.reconstruct_multiple(move |f: &Zp64, point: &[Fe]| {
            let begun = Instant::now();
            let values = handle.values(f, point[0]);
            handle.count(f, 1, begun);
            Some(values)
        })
    };
    let wall = started.elapsed().as_secs_f64();
    let stats = reconstructor.stats().clone();
    let per_output = reconstructor.output_stats();
    let outputs_with = |pick: &dyn Fn(&symbolica::poly::reconstruction::ReconstructionStats) -> usize| {
        per_output.iter().filter(|s| pick(s) > 0).count()
    };
    let output_factor_hypotheses = outputs_with(&|s| s.factor_hypotheses);
    let output_factor_reductions = outputs_with(&|s| s.factor_reductions);
    let output_denominator_fallbacks = outputs_with(&|s| s.denominator_fallbacks);
    let output_candidate_refutations = outputs_with(&|s| s.candidate_refutations);
    let batches = std::mem::take(&mut *batches.lock().unwrap());
    let batch_sizes: Vec<usize> = batches.iter().map(|(_, n)| *n).collect();
    let batch_summary = if batch_sizes.is_empty() {
        Value::Null
    } else {
        let mut sorted = batch_sizes.clone();
        sorted.sort_unstable();
        let mut per_prime: BTreeMap<u64, (usize, usize)> = BTreeMap::new();
        for (p, n) in &batches {
            let e = per_prime.entry(*p).or_default();
            e.0 += 1;
            e.1 += n;
        }
        json!({
            "batches": sorted.len(), "points": sorted.iter().sum::<usize>(),
            "min": sorted[0], "median": sorted[sorted.len() / 2], "max": sorted[sorted.len() - 1],
            "singletons": sorted.iter().filter(|&&n| n == 1).count(),
            "per_prime_batches_points": per_prime.values().map(|(b, n)| json!([b, n])).collect::<Vec<_>>(),
        })
    };
    let (exact, wrong, error) = match &results {
        Ok(results) => {
            let wrong = results
                .iter()
                .zip(&row.coefficients)
                .filter(|(r, c)| r.as_ref().ok() != Some(*c))
                .count()
                + row.coefficients.len().saturating_sub(results.len());
            (wrong == 0, wrong, None)
        }
        Err(e) => (false, row.coefficients.len(), Some(format!("{e:?}"))),
    };
    let counts = oracle.counts.lock().unwrap().clone();
    let total: usize = counts.values().sum();
    let name = arm.name;
    let per_prime: Vec<usize> = stats
        .used_primes
        .iter()
        .map(|p| counts.get(p).copied().unwrap_or(0))
        .collect();
    let (image_primes, check_primes): (Vec<(u64, usize)>, Vec<(u64, usize)>) = counts
        .iter()
        .map(|(&p, &n)| (p, n))
        .partition(|(p, _)| *p < SYMBOLICA_VERIFICATION_BASE);
    let image_points: usize = image_primes.iter().map(|(_, n)| n).sum();
    let check_points: usize = check_primes.iter().map(|(_, n)| n).sum();
    let peak = peak_rss_kib();
    let result = json!({
        "row": row.name, "arm": name, "engine": "symbolica 5a9c11487",
        "settings": {
            "reuse_coefficients": arm.reuse_coefficients, "reuse_rational_factors": arm.rational_factors,
            "reuse_row_support": arm.row_support, "adaptive_lifting": arm.adaptive,
            "verification_primes": arm.verification_primes, "hints": arm.hints, "batched_cores": arm.batched,
        },
        "hints": hinted, "exact": exact, "mismatches": wrong, "error": error,
        "oracle_points": total, "probes": stats.probes, "primes": stats.primes,
        "image_primes": image_primes.len(), "check_primes": check_primes.len(),
        "image_points": image_points, "check_points": check_points,
        "points_per_prime_in_order": per_prime,
        "points_per_image_prime": image_primes.iter().map(|(_, n)| n).collect::<Vec<_>>(),
        "points_per_check_prime": check_primes.iter().map(|(_, n)| n).collect::<Vec<_>>(),
        "support_reuses": stats.support_reuses, "support_fallbacks": stats.support_fallbacks,
        "support_resets": stats.support_resets,
        "successful_images": stats.successful_images, "poles": stats.poles,
        "attempts": stats.attempts, "unusable_primes": stats.unusable_primes,
        "univariate_interpolations": stats.univariate_interpolations,
        "degree_interpolations": stats.degree_interpolations,
        "factor_reductions": stats.factor_reductions,
        "factor_hypotheses": stats.factor_hypotheses,
        "denominator_fallbacks": stats.denominator_fallbacks,
        "candidate_refutations": stats.candidate_refutations,
        "unused_probes": stats.unused_probes, "batches_stat": stats.batches,
        "replayed_probes": stats.replayed_probes,
        "outputs_with": {
            "factor_hypotheses": output_factor_hypotheses, "factor_reductions": output_factor_reductions,
            "denominator_fallbacks": output_denominator_fallbacks,
            "candidate_refutations": output_candidate_refutations,
        },
        "batch_shape": batch_summary,
        "wall_seconds": wall, "oracle_seconds": oracle.seconds(),
        "reconstruction_seconds": wall - oracle.seconds(),
        "peak_rss_kib_process": peak,
    });
    eprintln!(
        "recon_bench: {} {:<22} exact {} ({} wrong) points {:>6} (img {} + chk {}) primes {}+{} reuses {} fallbacks {} \
         fhyp {} fred {} dfall {} refut {} unused {} batches {} recon {:.2} s peak {} MiB",
        row.name,
        name,
        exact,
        wrong,
        total,
        image_points,
        check_points,
        image_primes.len(),
        check_primes.len(),
        stats.support_reuses,
        stats.support_fallbacks,
        stats.factor_hypotheses,
        stats.factor_reductions,
        stats.denominator_fallbacks,
        stats.candidate_refutations,
        stats.unused_probes,
        batches.len(),
        wall - oracle.seconds(),
        peak / 1024,
    );
    result
}

/// `max(|a|, |b|)` of a primitive linear factor `a d + b` (dense ascending).
fn linear_height(dense: &[Integer]) -> Integer {
    let a = dense[1].abs();
    let b = dense[0].abs();
    if a > b { a } else { b }
}

/// Task 1: every denominator factored over Z. S1 keeps an output whose
/// denominator is a product of linear factors with roots `b / a`,
/// `|b|, a <= 64`.
fn audit(row: &Row) -> Value {
    let checks = SampledOptions::default().verification_points;
    let (mut split64, mut split128, mut split256, mut split_more, mut nonlinear) = (0, 0, 0, 0, 0);
    let mut constant = 0;
    let mut max_height = Integer::zero();
    let mut nonlinear_degrees: Vec<usize> = vec![];
    let mut distinct = std::collections::BTreeSet::new();
    let (mut thiele_need, mut s1_need, mut s1_need_all_split) = (0usize, 0usize, true);
    let mut heights_hist: BTreeMap<String, usize> = BTreeMap::new();
    let mut per_output = vec![];
    let (mut max_rest_degree, mut max_rest_bits, mut max_part_bits) = (0usize, 0u64, 0u64);
    let mut rest_bits_hist: BTreeMap<u64, usize> = BTreeMap::new();
    let mut part_bits_hist: BTreeMap<u64, usize> = BTreeMap::new();
    for (coefficient, dense) in row.coefficients.iter().zip(row.dense.iter()) {
        let n = dense.numerator.len() - 1;
        let d = dense.denominator.len() - 1;
        let zero = dense.numerator.iter().all(|c| c.is_zero());
        thiele_need = thiele_need.max(if zero { 1 } else { n + d + 1 });
        if coefficient.denominator.is_constant() {
            constant += 1;
            split64 += 1;
            s1_need = s1_need.max(n + 1);
            per_output.push(json!({"n": n, "d": d, "factors": 0, "height": "0"}));
            continue;
        }
        let mut height = Integer::zero();
        let mut linear = true;
        let mut factors = 0;
        // T3c: the non-split part R (irreducible factors of degree >= 2 and
        // linear factors with a root beyond S1's height), expanded.
        let mut rest = vec![Integer::one()];
        // ... and its square-free parts s_j (the factors of multiplicity j).
        let mut parts: BTreeMap<usize, Vec<Integer>> = BTreeMap::new();
        for (factor, multiplicity) in coefficient.denominator.factor() {
            if factor.is_constant() {
                continue;
            }
            factors += multiplicity;
            let dense = field::dense(&factor);
            if dense.len() == 2 {
                let h = linear_height(&dense);
                distinct.insert(format!("{}*d{:+}", dense[1], dense[0]));
                if h > Integer::from(64u64) {
                    for _ in 0..multiplicity {
                        rest = dense_mul(&rest, &dense);
                    }
                    let part = parts.entry(multiplicity).or_insert_with(|| vec![Integer::one()]);
                    *part = dense_mul(part, &dense);
                }
                if h > height {
                    height = h;
                }
            } else {
                linear = false;
                nonlinear_degrees.push(dense.len() - 1);
                for _ in 0..multiplicity {
                    rest = dense_mul(&rest, &dense);
                }
                let part = parts.entry(multiplicity).or_insert_with(|| vec![Integer::one()]);
                *part = dense_mul(part, &dense);
            }
        }
        let rest_degree = rest.len() - 1;
        let rest_bits = monic_bits(&rest);
        let part_bits = parts.values().map(|part| monic_bits(part)).max().unwrap_or(0);
        let part_degrees: Vec<(usize, usize)> = parts.iter().map(|(j, part)| (*j, part.len() - 1)).collect();
        if rest_degree > 0 {
            max_part_bits = max_part_bits.max(part_bits);
            *part_bits_hist.entry(part_bits / 16 * 16).or_default() += 1;
        }
        if rest_degree > 0 {
            max_rest_degree = max_rest_degree.max(rest_degree);
            max_rest_bits = max_rest_bits.max(rest_bits);
            *rest_bits_hist.entry(rest_bits / 16 * 16).or_default() += 1;
        }
        if height > max_height {
            max_height = height.clone();
        }
        let bucket = if !linear {
            nonlinear += 1;
            "nonlinear"
        } else if height <= Integer::from(64u64) {
            split64 += 1;
            "<=64"
        } else if height <= Integer::from(128u64) {
            split128 += 1;
            "<=128"
        } else if height <= Integer::from(256u64) {
            split256 += 1;
            "<=256"
        } else {
            split_more += 1;
            ">256"
        };
        *heights_hist.entry(bucket.to_owned()).or_default() += 1;
        if linear && height <= Integer::from(64u64) {
            s1_need = s1_need.max(n + 1);
        } else {
            s1_need_all_split = false;
            s1_need = s1_need.max(n + d + 1);
        }
        per_output.push(json!({"n": n, "d": d, "factors": factors, "height": height.to_string(), "linear": linear,
                               "rest_degree": rest_degree, "rest_bits": rest_bits,
                               "rest_part_bits": part_bits, "rest_parts": part_degrees,
                               "denominator_bits": monic_bits(&dense.denominator)}));
    }
    json!({
        "outputs": row.coefficients.len(),
        "constant_denominators": constant,
        "split_height_le_64": split64, "split_height_65_128": split128, "split_height_129_256": split256,
        "split_height_gt_256": split_more, "nonlinear_factor_outputs": nonlinear,
        "nonlinear_factor_degrees": nonlinear_degrees,
        "max_root_height": max_height.to_string(),
        "distinct_linear_factors": distinct.len(),
        "distinct_linear_factor_list": distinct.into_iter().collect::<Vec<_>>(),
        "all_split_le_64": s1_need_all_split,
        "points_per_later_prime_thiele": thiele_need + checks,
        "points_per_later_prime_s1": s1_need + checks,
        "max_rest_degree": max_rest_degree,
        "max_rest_bits": max_rest_bits,
        "rest_bits_histogram_by_16": rest_bits_hist,
        "max_rest_part_bits": max_part_bits,
        "rest_part_bits_histogram_by_16": part_bits_hist,
        "per_output": per_output,
    })
}

/// `a * b` over Z (dense ascending).
fn dense_mul(a: &[Integer], b: &[Integer]) -> Vec<Integer> {
    let mut out = vec![Integer::zero(); a.len() + b.len() - 1];
    for (i, x) in a.iter().enumerate() {
        for (j, y) in b.iter().enumerate() {
            out[i + j] = &out[i + j] + &(x * y);
        }
    }
    out
}

/// The largest `bits(num) + bits(den)` of the non-leading coefficients of
/// the monic `poly / lead`.
fn monic_bits(poly: &[Integer]) -> u64 {
    let Some(lead) = poly.last() else {
        return 0;
    };
    poly[..poly.len() - 1]
        .iter()
        .map(|c| bits(&Rational::from((c.clone(), lead.clone()))))
        .max()
        .unwrap_or(0)
}

/// The exact values a lift reconstructs for one output: numerator
/// coefficients over the leading denominator coefficient, then the
/// non-leading denominator coefficients over it (empty for zero).
fn exact_values(dense: &DenseRational) -> (usize, Vec<Rational>) {
    if dense.numerator.iter().all(|c| c.is_zero()) {
        return (0, vec![]);
    }
    let lead = dense.denominator.last().unwrap().clone();
    let lower = dense.denominator.len() - 1;
    let values = dense
        .numerator
        .iter()
        .chain(&dense.denominator[..lower])
        .map(|c| Rational::from((c.clone(), lead.clone())))
        .collect();
    (dense.numerator.len(), values)
}

fn bits(r: &Rational) -> u64 {
    r.numerator_ref().abs().significant_bits() as u64 + r.denominator_ref().significant_bits() as u64
}

/// Task 3: on the lift's first `count` reconstruction primes, after prime `r`
/// of every numerator coefficient: its maximal-quotient reconstruction from
/// the CRT residues, whether it is right, within the 32-bit margin, or a
/// repeat of the reconstruction after prime `r - 1`. Per prime: the most and
/// the total unfrozen numerator coefficients of an output under the margin,
/// the repeat and either rule, the wrong freezes, and the prime at which
/// every value of every output reconstructs (the lift's candidate).
fn curves(row: &Row, count: usize, s1_outputs: &[bool]) -> Value {
    let seed = ModularCommon::default().seed;
    let primes = lift::first_primes(seed, false, count);
    let outputs: Vec<(usize, Vec<Rational>)> = row.dense.iter().map(exact_values).collect();
    let mut residues: Vec<Vec<Integer>> = outputs.iter().map(|(_, v)| vec![Integer::zero(); v.len()]).collect();
    let mut previous: Vec<Vec<Option<Rational>>> = outputs.iter().map(|(_, v)| vec![None; v.len()]).collect();
    let mut modulus = Integer::one();
    let mut hist: BTreeMap<u64, usize> = BTreeMap::new();
    let mut per_output_max_bits = vec![];
    let mut total_numerator = 0;
    for (k, (n, values)) in outputs.iter().enumerate() {
        let mut most = 0;
        for value in &values[..*n] {
            let b = bits(value);
            *hist.entry(b / 64 * 64).or_default() += 1;
            most = most.max(b);
        }
        if s1_outputs[k] {
            total_numerator += n;
        }
        per_output_max_bits.push(most);
    }
    let mut rounds = vec![];
    let mut all_right_at = None;
    let mut margin_all_at = None;
    for (r, &prime) in primes.iter().enumerate() {
        let f = Zp64::new(prime);
        let next = &modulus * &Integer::from(prime);
        let (mut max_margin, mut max_repeat, mut max_any) = (0usize, 0usize, 0usize);
        let (mut sum_margin, mut sum_repeat, mut sum_any) = (0usize, 0usize, 0usize);
        let (mut wrong_frozen, mut right) = (0usize, 0usize);
        let mut all_right = true;
        let mut all_margin = true;
        let bound = lift::margin_bound(&next, lift::GUESS_MARGIN_BITS);
        // The nodes the NEXT prime needs (the lift's freeze rule: repeat or
        // margin), per scheme: Thiele, S1, T3 (S1 + frozen numerators of the
        // kept outputs), T3b (T3 + frozen denominators of the others).
        let (mut need_thiele, mut need_s1, mut need_t3, mut need_t3b) = (0usize, 0usize, 0usize, 0usize);
        let mut frozen_denominators = 0usize;
        for (k, (n, values)) in outputs.iter().enumerate() {
            let (mut u_margin, mut u_repeat, mut u_any) = (0, 0, 0);
            let mut denominator_frozen = true;
            for (i, value) in values.iter().enumerate() {
                let num = field::reduce(&f, value.numerator_ref());
                let den = field::reduce(&f, value.denominator_ref());
                let v = field::to_u64(&f, &f.div(&num, &den));
                residues[k][i] = if r == 0 {
                    Integer::from(v)
                } else {
                    Integer::chinese_remainder(
                        Integer::from(v),
                        std::mem::replace(&mut residues[k][i], Integer::zero()),
                        Integer::from(prime),
                        modulus.clone(),
                    )
                };
                let guess = Rational::maximal_quotient_reconstruction(&residues[k][i], &next, None).ok();
                let is_right = guess.as_ref() == Some(value);
                let margin = guess.as_ref().is_some_and(|g| lift::within_margin(g, &bound));
                let repeat = guess.is_some() && previous[k][i] == guess;
                all_right &= is_right;
                all_margin &= is_right && margin;
                if i < *n {
                    // numerator coefficients (T3 freezes these)
                    if is_right {
                        right += 1;
                    }
                    if (margin || repeat) && !is_right {
                        wrong_frozen += 1;
                    }
                    u_margin += usize::from(!margin);
                    u_repeat += usize::from(!repeat);
                    u_any += usize::from(!(margin || repeat));
                } else {
                    denominator_frozen &= margin || repeat;
                }
                previous[k][i] = guess;
            }
            if *n > 0 {
                let full = values.len(); // n + 1 + d nodes
                need_thiele = need_thiele.max(full);
                if s1_outputs[k] {
                    need_s1 = need_s1.max(*n);
                    need_t3 = need_t3.max(u_any);
                    need_t3b = need_t3b.max(u_any);
                } else {
                    need_s1 = need_s1.max(full);
                    need_t3 = need_t3.max(full);
                    if denominator_frozen {
                        frozen_denominators += 1;
                        need_t3b = need_t3b.max(u_any);
                    } else {
                        need_t3b = need_t3b.max(full);
                    }
                }
            }
            if s1_outputs[k] {
                max_margin = max_margin.max(u_margin);
                max_repeat = max_repeat.max(u_repeat);
                max_any = max_any.max(u_any);
                sum_margin += u_margin;
                sum_repeat += u_repeat;
                sum_any += u_any;
            }
        }
        modulus = next;
        if all_right && all_right_at.is_none() {
            all_right_at = Some(r + 1);
        }
        if all_margin && margin_all_at.is_none() {
            margin_all_at = Some(r + 1);
        }
        rounds.push(json!({
            "prime": r + 1, "modulus_bits": modulus.significant_bits(),
            "max_unfrozen_margin": max_margin, "max_unfrozen_repeat": max_repeat, "max_unfrozen_any": max_any,
            "total_unfrozen_margin": sum_margin, "total_unfrozen_repeat": sum_repeat, "total_unfrozen_any": sum_any,
            "right_numerator_values": right, "wrong_frozen": wrong_frozen,
            "next_prime_nodes": {"thiele": need_thiele, "s1": need_s1, "t3": need_t3, "t3b": need_t3b},
            "frozen_denominators_of_unsplit_outputs": frozen_denominators,
        }));
        if all_right_at.is_some_and(|a| r + 1 >= a + 2) {
            break;
        }
    }
    json!({
        "numerator_coefficients_under_s1": total_numerator,
        "height_histogram_bits_by_64": hist,
        "per_output_max_numerator_bits": per_output_max_bits,
        "all_values_right_after_prime": all_right_at,
        "all_values_right_and_within_margin_after_prime": margin_all_at,
        "rounds": rounds,
    })
}

/// T3b/T3c (not ignored): outputs whose denominators do not split into small
/// rational roots (irreducible quadratics, a large root) keep Thiele's need
/// under S1, so S1 and T3 on the kept outputs save no point; with their
/// non-split parts lifted by the source (T3c) or their denominators frozen
/// by the lift (T3b) they are interpolated as with S1, and the rows are the
/// same with fewer points. With `mutate` every frozen output (kept, lifted
/// or frozen denominator) is refuted at its prime and the rows are still
/// exact.
#[test]
fn t3b_frozen_denominators_cut_the_points_of_unsplit_outputs() {
    let context = CoefficientContext::try_new(["d"]).unwrap();
    let texts = unsplit_texts();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let row = Row::from_texts("t3b", &texts, &context);
    let arm = |name: &str| ARMS.iter().find(|arm| arm.name == name).unwrap();
    let s1 = run_rustred(&row, arm("s1+ev"), &context);
    let frozen = run_rustred(&row, arm("s1+ev+freeze"), &context);
    let mutated = run_rustred(&row, arm("s1+ev+freeze:mutate"), &context);
    for result in [&s1, &frozen, &mutated] {
        assert_eq!(result["exact"], true, "{result}");
        assert_eq!(result["reconstruction_primes"], s1["reconstruction_primes"], "{result}");
    }
    assert!(s1["reconstruction_primes"].as_u64().unwrap() >= 5, "{s1}");
    let denominators = |result: &Value| {
        result["freeze_rounds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["frozen_denominators"].as_u64().unwrap())
            .max()
            .unwrap_or(0)
    };
    let rests = |result: &Value| {
        result["freeze_rounds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["lifted_rests"].as_u64().unwrap())
            .max()
            .unwrap_or(0)
    };
    // T3c lifts the non-split parts (the quadratics, the large root) long
    // before the lift freezes the expanded denominators (T3b).
    assert!(rests(&frozen) >= 3, "{frozen}");
    assert_eq!(frozen["frozen_refuted"], 0, "{frozen}");
    assert!(
        frozen["oracle_points"].as_u64().unwrap() < s1["oracle_points"].as_u64().unwrap(),
        "{frozen} {s1}"
    );
    assert!(mutated["frozen_used"].as_u64().unwrap() > 0, "{mutated}");
    assert_eq!(mutated["frozen_used"], mutated["frozen_refuted"], "{mutated}");
    assert!(rests(&mutated) + denominators(&mutated) >= 1, "{mutated}");
}

/// The unsplit test functions of
/// [`t3b_frozen_denominators_cut_the_points_of_unsplit_outputs`]: irreducible
/// quadratics (one squared, one irreducible over Q that may split modulo a
/// prime), a large root, a polynomial and zero.
fn unsplit_texts() -> Vec<String> {
    let a = "1427247692705959881058285969449495136382758969";
    let b = "2120895147045314119491609587512844743630072114";
    let c = "542101086242752217003726400434970855712890636";
    let e = "602400691612421918536387328824478011400331732";
    // ~300-bit numerator coefficients: six primes or so.
    let texts = [
        format!("({a}*{b}*d^5+{b}*{c}*d^2-{c}*{e})/((d^2+d+7)*(d-3)^2)"),
        format!("({b}*{e}*d^4-{e}*{a}*d+7)/((2*d^2-3*d+5)^2*(d+1))"),
        format!("({c}*{a}*d^3+{a}*{e})/((d-2)*(3*d+5))"),
        format!("({e}*d^2-{b}*d+{c})/(d-{e})"),
        format!("{a}*{c}*d^4+{c}/7"),
        "0".to_owned(),
        "(d+1)/(d^2-2)".to_owned(),
    ];
    texts.to_vec()
}

/// Option B (not ignored): with learned denominator factors (B1), partly
/// known denominators (B2) and the reduced normalization (B3), the unsplit
/// row (plus an output whose denominator has a small root, a small quadratic
/// and a large root) is exact, nothing learned is refuted and it needs no
/// more points than S1 + T2 + T3 (each stage: than the one before); with
/// every learned product, known part and normalization made wrong
/// (`mutate`) the row is still exact and every use is refuted.
#[test]
fn b_learned_factors_keep_the_rows_and_wrong_ones_are_refuted() {
    let context = CoefficientContext::try_new(["d"]).unwrap();
    let a = "1427247692705959881058285969449495136382758969";
    let e = "602400691612421918536387328824478011400331732";
    let mut texts = unsplit_texts();
    texts.push(format!("({a}*d^3-{e})/((d^2+d+7)*(d-{e})*(5*d-1))"));
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let row = Row::from_texts("b1", &texts, &context);
    let arm = |name: &str| ARMS.iter().find(|arm| arm.name == name).unwrap();
    let frozen = run_rustred(&row, arm("s1+ev+freeze"), &context);
    assert_eq!(frozen["exact"], true, "{frozen}");
    let points = |result: &Value| result["oracle_points"].as_u64().unwrap();
    let mut b1 = None;
    let mut b2 = None;
    for name in [
        "b1",
        "b1:mutate",
        "b1+b2",
        "b1+b2:mutate",
        "b1+b2+b3",
        "b1+b2+b3:mutate",
    ] {
        let result = run_rustred(&row, arm(name), &context);
        assert_eq!(result["exact"], true, "{name}: {result}");
        let used = result["factor_used"].as_u64().unwrap();
        let refuted = result["factor_refuted"].as_u64().unwrap();
        assert!(used > 0, "{name}: no learned factor used: {result}");
        let partial_used = result["partial_used"].as_u64().unwrap();
        let partial_refuted = result["partial_refuted"].as_u64().unwrap();
        if name.starts_with("b1+b2") {
            assert!(
                partial_used > 0,
                "{name}: no partly known denominator used: {result}"
            );
            if name.ends_with(":mutate") {
                assert_eq!(partial_refuted, partial_used, "{name}: {result}");
            } else {
                assert_eq!(partial_refuted, 0, "{name}: {result}");
                assert!(points(&result) <= b1.unwrap(), "{name}: {result}");
            }
        } else {
            assert_eq!(partial_used, 0, "{name}: {result}");
        }
        let scale_used = result["scale_used"].as_u64().unwrap();
        let scale_refuted = result["scale_refuted"].as_u64().unwrap();
        if name.starts_with("b1+b2+b3") {
            assert!(scale_used > 0, "{name}: no scaled image: {result}");
            if name.ends_with(":mutate") {
                assert_eq!(scale_refuted, scale_used, "{name}: {result}");
            } else {
                assert_eq!(scale_refuted, 0, "{name}: {result}");
                assert!(points(&result) <= b2.unwrap(), "{name}: {result}");
            }
        } else {
            assert_eq!(scale_used, 0, "{name}: {result}");
        }
        match name {
            "b1" => b1 = Some(points(&result)),
            "b1+b2" => b2 = Some(points(&result)),
            _ => {}
        }
        if name.ends_with(":mutate") {
            assert_eq!(
                refuted, used,
                "{name}: every wrong learned factor refuted: {result}"
            );
        } else {
            assert_eq!(
                refuted, 0,
                "{name}: an honest learned factor refuted: {result}"
            );
            assert_eq!(result["frozen_refuted"], 0, "{name}: {result}");
            assert!(
                points(&result) <= points(&frozen),
                "{name}: {result} vs {frozen}"
            );
        }
        eprintln!(
            "{name}: points {} (s1+ev+freeze {}), learned factors used {used} refuted {refuted} \
             (partly known denominators {partial_used} / {partial_refuted}, scaled images {scale_used} / \
             {scale_refuted})",
            points(&result),
            points(&frozen)
        );
    }
}

/// sym-5a9c-b4b5 B4 test functions: numerator values far larger than
/// their common scalar denominator (about 2^200 over 2^120), with a kept
/// denominator of small roots (lifted as `g = f K_int` by B3), with a
/// constant one, with an irreducible quadratic and a large root (B1, B2), and
/// zero.
fn scalar_texts() -> Vec<String> {
    let a = "1606938044258990275541962092341162602522202993782792835301611";
    let b = "1427247692705959881058285969449495136382746771";
    let c = "1329227995784915872903807060280345027";
    let e = "602400691612421918536387328824478011400331732";
    vec![
        format!("(7+{a}*d+{b}*d^3)/({c}*(d-3)^2*(2*d+1))"),
        format!("(11*d^2-{a}*d+{b})/({c}*(d+5))"),
        format!("({a}*d^3+{b}*d+7)/{c}"),
        format!("({b}*d^2+7*d-{a})/({c}*(d^2+d+7)*(d-{e}))"),
        "0".to_owned(),
    ]
}

/// sym-5a9c-b4b5 B4 (not ignored): with frozen scalar denominators the
/// scalar row is exact with fewer points than B1 + B2 + B3, no reused value
/// or learned object refuted; with B4's values made wrong (`:mutate4`, B1 to
/// B3 honest) and with every stage made wrong (`:mutate`) the row is still
/// exact, every frozen solve holding a reused value is refuted at the check
/// points and every candidate holding one that reached a verification prime
/// was refuted there.
#[test]
fn b4_frozen_scalar_denominators_keep_the_rows_and_wrong_ones_are_refuted() {
    let context = CoefficientContext::try_new(["d"]).unwrap();
    let texts = scalar_texts();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let row = Row::from_texts("b4", &texts, &context);
    let arm = |name: &str| ARMS.iter().find(|arm| arm.name == name).unwrap();
    let count = |result: &Value, key: &str| result[key].as_u64().unwrap();
    let b3 = run_rustred(&row, arm("b1+b2+b3"), &context);
    assert_eq!(b3["exact"], true, "{b3}");
    assert_eq!(count(&b3, "b4_used") + count(&b3, "reuse_values"), 0, "{b3}");
    let b4 = run_rustred(&row, arm("b1+b2+b3+b4"), &context);
    assert_eq!(b4["exact"], true, "{b4}");
    assert!(count(&b4, "b4_used") > 0 && count(&b4, "reuse_values") > 0, "{b4}");
    for key in ["b4_refuted", "reuse_refuted", "factor_refuted", "frozen_refuted"] {
        assert_eq!(count(&b4, key), 0, "{key}: {b4}");
    }
    assert!(
        count(&b4, "oracle_points") < count(&b3, "oracle_points"),
        "{b4} vs {b3}"
    );
    for name in ["b1+b2+b3+b4:mutate4", "b1+b2+b3+b4:mutate"] {
        let result = run_rustred(&row, arm(name), &context);
        assert_eq!(result["exact"], true, "{name}: {result}");
        let (used, refuted) = (count(&result, "b4_used"), count(&result, "b4_refuted"));
        assert!(used > 0 && refuted == used, "{name}: {result}");
        let verified = count(&result, "reuse_verified");
        assert_eq!(count(&result, "reuse_refuted"), verified, "{name}: {result}");
        if name.ends_with(":mutate") {
            assert_eq!(
                count(&result, "factor_refuted"),
                count(&result, "factor_used"),
                "{name}: {result}"
            );
        }
        eprintln!(
            "{name}: points {} (b1+b2+b3+b4 {}), B4 solves {used} / {refuted} refuted, candidates with reuse \
             {verified} / {} refuted",
            count(&result, "oracle_points"),
            count(&b4, "oracle_points"),
            count(&result, "reuse_refuted")
        );
    }
    eprintln!(
        "b4: points {} (b1+b2+b3 {}), primes {}+{} ({}+{}), reused values {}, B4 solves {}, candidates with \
         reuse verified {}",
        count(&b4, "oracle_points"),
        count(&b3, "oracle_points"),
        count(&b4, "reconstruction_primes"),
        count(&b4, "verification_primes"),
        count(&b3, "reconstruction_primes"),
        count(&b3, "verification_primes"),
        count(&b4, "reuse_values"),
        count(&b4, "b4_used"),
        count(&b4, "reuse_verified")
    );
}

/// sym-5a9c-b4b5 B5: dense numerators of degree 24 and 19 with short Taylor
/// coefficients around 2 and -5 over kept denominators: the first with a
/// long middle `b_8 .. b_16` (~2^200), the second all short.
fn taylor_texts() -> Vec<String> {
    let h = "1606938044258990275541962092341162602522202993782792835301376"; // 2^200
    let first: Vec<String> = (0..=24)
        .map(|k| {
            if (8..=16).contains(&k) {
                format!("({h}+{})*(d-2)^{k}", 1000 + k)
            } else {
                format!("{}*(d-2)^{k}", k + 1)
            }
        })
        .collect();
    let second: Vec<String> = (0..=19).map(|k| format!("{}*(d+5)^{k}", k % 7 + 1)).collect();
    vec![
        format!("({})/((d-3)^2*(2*d+1))", first.join("+")),
        format!("({})/(7*(d+1)*(d-7))", second.join("+")),
        "0".to_owned(),
    ]
}

/// sym-5a9c-b4b5 B5 (not ignored): with Taylor forms the dense row is exact
/// with fewer points than B1 + B2 + B3 + B4, no form, reused value or
/// learned object refuted; with B5's forms made wrong (`:mutate5`, B1 to B4
/// honest) and with every stage made wrong (`:mutate`) the row is still
/// exact, every shifted solve is refuted at the check points and every
/// expanded candidate that reached a verification prime was refuted there.
#[test]
fn b5_taylor_forms_keep_the_rows_and_wrong_ones_are_refuted() {
    let context = CoefficientContext::try_new(["d"]).unwrap();
    let texts = taylor_texts();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let row = Row::from_texts("b5", &texts, &context);
    let arm = |name: &str| ARMS.iter().find(|arm| arm.name == name).unwrap();
    let count = |result: &Value, key: &str| result[key].as_u64().unwrap();
    let b4 = run_rustred(&row, arm("b1+b2+b3+b4"), &context);
    assert_eq!(b4["exact"], true, "{b4}");
    assert_eq!(count(&b4, "b5_used") + count(&b4, "taylor_forms"), 0, "{b4}");
    let b5 = run_rustred(&row, arm("b1+b2+b3+b4+b5"), &context);
    assert_eq!(b5["exact"], true, "{b5}");
    assert!(count(&b5, "b5_used") > 0 && count(&b5, "taylor_forms") > 0, "{b5}");
    for key in [
        "b5_refuted",
        "expanded_refuted",
        "b4_refuted",
        "reuse_refuted",
        "factor_refuted",
        "frozen_refuted",
    ] {
        assert_eq!(count(&b5, key), 0, "{key}: {b5}");
    }
    assert!(
        count(&b5, "oracle_points") < count(&b4, "oracle_points"),
        "{b5} vs {b4}"
    );
    for name in ["b1+b2+b3+b4+b5:mutate5", "b1+b2+b3+b4+b5:mutate"] {
        let result = run_rustred(&row, arm(name), &context);
        assert_eq!(result["exact"], true, "{name}: {result}");
        let (used, refuted) = (count(&result, "b5_used"), count(&result, "b5_refuted"));
        assert_eq!(refuted, used, "{name}: {result}");
        let verified = count(&result, "expanded_verified");
        assert_eq!(count(&result, "expanded_refuted"), verified, "{name}: {result}");
        if name.ends_with(":mutate5") {
            assert!(used > 0, "{name}: {result}");
            assert_eq!(count(&result, "b4_refuted"), 0, "{name}: {result}");
        } else {
            assert_eq!(
                count(&result, "factor_refuted"),
                count(&result, "factor_used"),
                "{name}: {result}"
            );
        }
        eprintln!(
            "{name}: points {} (b1+b2+b3+b4+b5 {}), B5 solves {used} / {refuted} refuted, expanded candidates \
             {verified} / {} refuted",
            count(&result, "oracle_points"),
            count(&b5, "oracle_points"),
            count(&result, "expanded_refuted")
        );
    }
    eprintln!(
        "b5: points {} (b1+b2+b3+b4 {}), primes {}+{} ({}+{}), forms {}, expanded {}, B5 solves {}",
        count(&b5, "oracle_points"),
        count(&b4, "oracle_points"),
        count(&b5, "reconstruction_primes"),
        count(&b5, "verification_primes"),
        count(&b4, "reconstruction_primes"),
        count(&b4, "verification_primes"),
        count(&b5, "taylor_forms"),
        count(&b5, "taylor_expanded"),
        count(&b5, "b5_used")
    );
}

fn write(path: &std::path::Path, value: &Value) {
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}

/// The harness (see the module docs). Ignored: run by hand on real rows.
#[test]
#[ignore = "replay-recon-opt harness: needs RECON_BENCH_ROWS (real five-loop rows) and a release build"]
fn recon_bench() {
    let Ok(rows) = std::env::var("RECON_BENCH_ROWS") else {
        eprintln!("recon_bench: RECON_BENCH_ROWS unset: nothing to do");
        return;
    };
    let out = std::path::PathBuf::from(std::env::var("RECON_BENCH_OUT").expect("RECON_BENCH_OUT"));
    std::fs::create_dir_all(&out).unwrap();
    let arms: Option<Vec<String>> = std::env::var("RECON_BENCH_ARMS")
        .ok()
        .map(|v| v.split(',').map(str::to_owned).collect());
    let symbolica: Vec<String> = std::env::var("RECON_BENCH_SYMBOLICA")
        .map(|v| v.split(',').map(str::to_owned).collect())
        .unwrap_or_default();
    let symbolica_arms: Option<Vec<String>> = std::env::var("RECON_BENCH_SYMBOLICA_ARMS")
        .ok()
        .map(|v| v.split(',').map(str::to_owned).collect());
    // Skip the audit and the freezing curves (arms only).
    let light = std::env::var("RECON_BENCH_LIGHT").is_ok_and(|v| v == "1");
    let context = CoefficientContext::try_new(["d"]).unwrap();
    for item in rows.split(',') {
        let (name, path) = item.split_once('=').expect("name=path");
        let row = load(name, path, &context);
        eprintln!("recon_bench: {name}: loaded, peak {} MiB", peak_rss_kib() / 1024);
        if light {
            for arm in &ARMS {
                if arms.as_ref().is_some_and(|a| !a.iter().any(|x| x == arm.name)) {
                    continue;
                }
                let result = run_rustred(&row, arm, &context);
                write(&out.join(format!("{name}.{}.json", arm.name.replace([':', '+'], "_"))), &result);
                eprintln!("recon_bench: {name}: after {}, peak {} MiB", arm.name, peak_rss_kib() / 1024);
            }
            if symbolica.iter().any(|s| s == name) {
                for arm in &SYM_ARMS {
                    if symbolica_arms.as_ref().is_some_and(|a| !a.iter().any(|x| x == arm.name)) {
                        continue;
                    }
                    let result = run_symbolica(&row, arm, &context);
                    write(&out.join(format!("{name}.{}.json", arm.name)), &result);
                }
            }
            continue;
        }
        let audit = audit(&row);
        let s1_outputs: Vec<bool> = audit["per_output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| {
                o["factors"] == 0
                    || (o["linear"] == true
                        && o["height"].as_str().unwrap().parse::<u64>().is_ok_and(|h| h <= 64))
            })
            .collect();
        let started = Instant::now();
        let curves = curves(&row, 40, &s1_outputs);
        eprintln!(
            "recon_bench: {name}: audit {} of {} split (<= 64), {} nonlinear; points per later prime Thiele {} S1 {}; \
             curves in {:.1} s (all right after prime {}, within margin after prime {})",
            audit["split_height_le_64"],
            audit["outputs"],
            audit["nonlinear_factor_outputs"],
            audit["points_per_later_prime_thiele"],
            audit["points_per_later_prime_s1"],
            started.elapsed().as_secs_f64(),
            curves["all_values_right_after_prime"],
            curves["all_values_right_and_within_margin_after_prime"],
        );
        write(
            &out.join(format!("{name}.json")),
            &json!({"row": name, "path": path, "family": row.family, "outputs": row.coefficients.len(),
                    "audit": audit, "curves": curves}),
        );
        for arm in &ARMS {
            if arms.as_ref().is_some_and(|a| !a.iter().any(|x| x == arm.name)) {
                continue;
            }
            let result = run_rustred(&row, arm, &context);
            write(&out.join(format!("{name}.{}.json", arm.name.replace([':', '+'], "_"))), &result);
        }
        if symbolica.iter().any(|s| s == name) {
            for arm in &SYM_ARMS {
                if symbolica_arms.as_ref().is_some_and(|a| !a.iter().any(|x| x == arm.name)) {
                    continue;
                }
                let result = run_symbolica(&row, arm, &context);
                write(&out.join(format!("{name}.{}.json", arm.name)), &result);
            }
        }
    }
}
