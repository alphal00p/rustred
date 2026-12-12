//! Tests of [`reconstruct_univariate`] on Symbolica's reconstructor: exact
//! results with and without denominator hints, a resumed run that repeats no
//! logged probe, the fail-closed fresh-prime verification (a perturbed
//! candidate is caught), the absent-points protocol of batch callers, a
//! resource budget between two rounds, and the leave-one-prime-out retry.

use std::collections::{BTreeSet, HashSet};
use std::io;
use std::sync::Mutex;
use std::time::Duration;

use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
use symbolica::domains::integer::Integer;
use symbolica::domains::rational::Rational;

use super::super::checkpoint::FileProbeLog;
use super::super::driver::{
    BlackBox, PrimeBlackBox, ProbeFailure, ProbeLog, ProbeResult, Reconstruction,
    ReconstructionError, UnivariateOptions,
};
use super::super::rational::RationalFunction;
use super::*;

fn q(numerator: i64, denominator: i64) -> Rational {
    &Rational::from(Integer::from(numerator)) / &Rational::from(Integer::from(denominator))
}

/// The product of `(x - root)` over `roots`, times `scale`.
fn with_roots(scale: Rational, roots: &[Rational]) -> Vec<Rational> {
    let mut polynomial = vec![scale];
    for root in roots {
        let mut next = vec![Rational::zero(); polynomial.len() + 1];
        for (i, c) in polynomial.iter().enumerate() {
            next[i] = &next[i] - &(c * root);
            next[i + 1] = &next[i + 1] + c;
        }
        polynomial = next;
    }
    polynomial
}

/// `numerator / denominator` in RustRed's normal form (coprime inputs).
fn function(numerator: Vec<Rational>, denominator: Vec<Rational>) -> RationalFunction {
    let low = denominator
        .iter()
        .find(|c| !c.is_zero())
        .cloned()
        .expect("nonzero");
    RationalFunction {
        numerator: numerator.iter().map(|c| c / &low).collect(),
        denominator: denominator.iter().map(|c| c / &low).collect(),
    }
}

/// IBP-like functions: numerators with large rational coefficients over
/// products of linear factors with small roots (shared between functions).
fn ibp_like() -> Vec<RationalFunction> {
    let roots = [q(2, 1), q(-3, 1), q(7, 2), q(4, 3), q(-1, 2), q(5, 1)];
    let big = |k: i64| {
        &Rational::from(Integer::from(1_000_000_007i64 * (k + 3) - 17))
            / &Rational::from(Integer::from(97 * k + 1001))
    };
    (0..6)
        .map(|k| {
            let numerator: Vec<Rational> = (0..(4 + 2 * k)).map(|i| big(i * 7 + k)).collect();
            let denominator = with_roots(
                q(3 + k, 1),
                &[
                    roots[k as usize].clone(),
                    roots[(k as usize + 1) % 6].clone(),
                    roots[(k as usize + 1) % 6].clone(),
                ],
            );
            function(numerator, denominator)
        })
        .chain([
            RationalFunction::zero(),
            RationalFunction::constant(q(-5, 7)),
        ])
        .collect()
}

/// A black box of known functions that records every point it probes.
struct Known {
    functions: Vec<RationalFunction>,
    /// Added to every value of function `.1` at every prime (a perturbed
    /// black box), or at the first prime it serves only when `.2`.
    perturb: Option<(u64, usize, bool)>,
    /// Points that have values; the others are absent ([`ProbeFailure::ABSENT`]).
    present: Option<HashSet<(u64, u64)>>,
    probed: Mutex<Vec<(u64, u64)>>,
    primes: Mutex<Vec<u64>>,
}

impl Known {
    fn new(functions: Vec<RationalFunction>) -> Self {
        Self {
            functions,
            perturb: None,
            present: None,
            probed: Mutex::default(),
            primes: Mutex::default(),
        }
    }

    fn probed(&self) -> Vec<(u64, u64)> {
        self.probed.lock().unwrap().clone()
    }
}

struct KnownPrime<'a> {
    owner: &'a Known,
    prime: u64,
    field: Zp64,
    images: Vec<(Vec<Zp>, Vec<Zp>)>,
    perturb: Option<(u64, usize)>,
}

impl<'a> BlackBox for &'a Known {
    type Prime = KnownPrime<'a>;

    fn outputs(&self) -> usize {
        self.functions.len()
    }

    fn at_prime(&self, prime: u64) -> Option<KnownPrime<'a>> {
        let field = Zp64::new(prime);
        let images = self
            .functions
            .iter()
            .map(|f| f.image(&field))
            .collect::<Option<Vec<_>>>()?;
        let mut primes = self.primes.lock().unwrap();
        let first = primes.is_empty();
        primes.push(prime);
        let perturb = self
            .perturb
            .filter(|&(_, _, once)| !once || first)
            .map(|(by, output, _)| (by, output));
        Some(KnownPrime {
            owner: self,
            prime,
            field,
            images,
            perturb,
        })
    }
}

impl PrimeBlackBox for KnownPrime<'_> {
    fn probe(&self, xs: &[u64]) -> Vec<ProbeResult> {
        let field = &self.field;
        self.owner
            .probed
            .lock()
            .unwrap()
            .extend(xs.iter().map(|&x| (self.prime, x)));
        xs.iter()
            .map(|&x| {
                if let Some(present) = &self.owner.present
                    && !present.contains(&(self.prime, x))
                {
                    return Err(ProbeFailure::ABSENT);
                }
                let point = field.to_element(x);
                self.images
                    .iter()
                    .enumerate()
                    .map(|(index, (n, d))| {
                        let inverse = field
                            .try_inv(&horner(field, d, &point))
                            .ok_or(ProbeFailure("pole"))?;
                        let mut value = field.mul(&horner(field, n, &point), &inverse);
                        if let Some((by, output)) = self.perturb
                            && output == index
                        {
                            value = field.add(&value, &field.to_element(by));
                        }
                        Ok(field.from_element(&value))
                    })
                    .collect()
            })
            .collect()
    }
}

fn options() -> UnivariateOptions {
    UnivariateOptions {
        bunch: 4,
        parallel_bunches: 2,
        ..Default::default()
    }
}

fn scratch(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rr-engine-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn functions_are_exact_with_and_without_hints() {
    let functions = ibp_like();
    let plain_box = Known::new(functions.clone());
    let plain = reconstruct_univariate(&&plain_box, &&plain_box, &options(), None).unwrap();
    assert_eq!(plain.functions, functions);
    assert_eq!(plain.report.zero_functions, 1);
    assert!(plain.report.calls >= 1 && plain.report.probes > 0);
    // Learned hints: the small roots of every denominator, from the first prime.
    let split_box = Known::new(functions.clone());
    let split = UnivariateOptions {
        split_denominators: true,
        ..options()
    };
    let learned = reconstruct_univariate(&&split_box, &&split_box, &split, None).unwrap();
    assert_eq!(learned.functions, functions);
    assert_eq!(learned.report.known_denominators, 6);
    // Explicit hints, among them a wrong one (it costs points, never the result).
    let hinted_box = Known::new(functions.clone());
    let roots = [(2, 1), (-3, 1), (7, 2), (4, 3), (-1, 2), (5, 1)];
    let hints = UnivariateOptions {
        denominator_hints: vec![DenominatorHint::root(11, 1, 1)],
        output_denominator_hints: (0..6)
            .flat_map(|output| {
                let (a, b) = roots[output];
                let (c, e) = roots[(output + 1) % 6];
                [
                    (output, DenominatorHint::root(a, b, 1)),
                    (output, DenominatorHint::root(c, e, 2)),
                ]
            })
            .collect(),
        ..options()
    };
    let hinted = reconstruct_univariate(&&hinted_box, &&hinted_box, &hints, None).unwrap();
    assert_eq!(hinted.functions, functions);
    let calls = |b: &Known| b.probed().len();
    eprintln!(
        "probes: plain {} learned {} hinted {}",
        calls(&plain_box),
        calls(&split_box),
        calls(&hinted_box)
    );
    // A hint of an output that does not exist is refused.
    let bad = UnivariateOptions {
        output_denominator_hints: vec![(functions.len(), DenominatorHint::root(1, 1, 1))],
        ..options()
    };
    assert!(matches!(
        reconstruct_univariate(&&plain_box, &&plain_box, &bad, None),
        Err(ReconstructionError::InvalidOptions(_))
    ));
}

/// A probe log whose appends fail once `budget` records are written, as a
/// killed process stops after its last complete append; it remembers what it
/// wrote.
struct Interrupting {
    inner: FileProbeLog,
    budget: usize,
    written: BTreeSet<(u64, u64)>,
}

impl ProbeLog for Interrupting {
    fn load(&mut self, prime: u64) -> io::Result<Vec<(u64, Option<Vec<u64>>)>> {
        self.inner.load(prime)
    }
    fn record(&mut self, prime: u64, probes: &[(u64, Option<Vec<u64>>)]) -> io::Result<()> {
        if self.budget < probes.len() {
            return Err(io::Error::other("interrupted"));
        }
        self.budget -= probes.len();
        self.inner.record(prime, probes)?;
        self.written.extend(probes.iter().map(|(x, _)| (prime, *x)));
        Ok(())
    }
}

/// The checkpoint contract: a run interrupted after any number of logged
/// probes and resumed from its log gives the identical result, and the
/// resumed run probes no point that the log holds (0 redundant probes); the
/// only points probed twice are those of the round whose append failed.
#[test]
fn a_resumed_run_repeats_no_logged_probe() {
    let functions = ibp_like();
    let reference_box = Known::new(functions.clone());
    let reference =
        reconstruct_univariate(&&reference_box, &&reference_box, &options(), None).unwrap();
    let total = reference_box.probed().len();
    let round = options().bunch * options().parallel_bunches;
    for budget in [0, 1, 9, total / 3, total / 2, total - 3] {
        let dir = scratch(&format!("resume-{budget}"));
        let key = [0x33; 32];
        let first_box = Known::new(functions.clone());
        let mut interrupted = Interrupting {
            inner: FileProbeLog::new(&dir, key, functions.len()).unwrap(),
            budget,
            written: BTreeSet::new(),
        };
        let stopped =
            reconstruct_univariate(&&first_box, &&first_box, &options(), Some(&mut interrupted));
        assert!(
            matches!(stopped, Err(ReconstructionError::Log(_))),
            "{budget}: {stopped:?}"
        );
        let written = std::mem::take(&mut interrupted.written);
        drop(interrupted);
        let probed_first: BTreeSet<(u64, u64)> = first_box.probed().into_iter().collect();
        let second_box = Known::new(functions.clone());
        let mut log = FileProbeLog::new(&dir, key, functions.len()).unwrap();
        let resumed =
            reconstruct_univariate(&&second_box, &&second_box, &options(), Some(&mut log)).unwrap();
        assert_eq!(resumed.functions, reference.functions, "{budget}");
        let probed_again: Vec<(u64, u64)> = second_box.probed();
        let repeated: Vec<&(u64, u64)> = probed_again
            .iter()
            .filter(|point| written.contains(point))
            .collect();
        assert!(
            repeated.is_empty(),
            "{budget}: logged probes repeated: {repeated:?}"
        );
        // Probed in both runs: only the round that could not be logged (and
        // the verification, which is never logged).
        let lost = probed_again
            .iter()
            .filter(|point| probed_first.contains(point))
            .count();
        assert!(
            lost <= round + options().verify_points,
            "{budget}: {lost} points probed in both runs"
        );
        assert_eq!(log.loaded, written.len(), "{budget}");
        assert_eq!(resumed.report.replayed_probes, written.len(), "{budget}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The caller-side verification is the authority: a black box that is wrong
/// at every reconstruction prime gives a candidate that Symbolica accepts;
/// the verifier catches it at a fresh prime, every round, and the call fails.
#[test]
fn a_perturbed_candidate_is_caught_at_the_fresh_prime() {
    let functions = ibp_like();
    let mut wrong = Known::new(functions.clone());
    wrong.perturb = Some((1, 2, false));
    let verifier = Known::new(functions.clone());
    let result = reconstruct_univariate(&&wrong, &&verifier, &options(), None);
    match result {
        Err(ReconstructionError::Verification { rounds, failed }) => {
            assert_eq!((rounds, failed), (options().max_verifications, 1));
        }
        other => panic!("{other:?}"),
    }
    // The check itself: a candidate with one coefficient off fails, the
    // exact one passes, at the same fresh prime.
    let run = Run {
        outputs: functions.len(),
        log: None,
        known: HashMap::new(),
        loaded: BTreeMap::new(),
        reports: Vec::new(),
        used: BTreeSet::new(),
        skipped: BTreeSet::new(),
        absent: BTreeMap::new(),
        probed: HashMap::new(),
        probe_seconds: 0.0,
        totals: Totals::default(),
    };
    let mut perturbed = functions.clone();
    perturbed[3].numerator[1] = &perturbed[3].numerator[1] + &q(1, 1_000_000_007);
    for (candidate, failed) in [(&functions, None), (&perturbed, Some(3))] {
        let mut report = ReconstructionReport::default();
        let mut stream = reconstruction_primes(4).into_iter();
        let flags = verify(
            &&verifier,
            candidate,
            &options(),
            &mut stream,
            &run,
            &mut report,
        )
        .unwrap();
        let found: Vec<usize> = (0..flags.len()).filter(|&i| flags[i]).collect();
        assert_eq!(found, failed.into_iter().collect::<Vec<_>>());
        assert_eq!(report.verifications.len(), 1);
    }
}

/// A corrupted image at the first prime that the black box serves (same
/// support, wrong values) never lifts; leaving that prime out recovers the
/// function exactly.
#[test]
fn a_corrupted_prime_is_left_out() {
    let functions = ibp_like();
    let mut corrupted = Known::new(functions.clone());
    corrupted.perturb = Some((5, 1, true));
    let verifier = Known::new(functions.clone());
    let result = reconstruct_univariate(&&corrupted, &&verifier, &options(), None).unwrap();
    assert_eq!(result.functions, functions);
    assert_eq!(result.report.recovered, 1);
}

/// Batch callers: a black box without values names the points it lacks; once
/// they are in the log, the next call goes further, and the last one ends
/// with the result of a direct run.
#[test]
fn absent_points_are_named_until_the_log_has_them() {
    let functions = ibp_like();
    let direct_box = Known::new(functions.clone());
    let direct = reconstruct_univariate(&&direct_box, &&direct_box, &options(), None).unwrap();
    let truth = Known::new(functions.clone());
    let verifier = Known::new(functions.clone());
    let dir = scratch("absent");
    let mut present = HashSet::new();
    let mut rounds = 0;
    let found: Reconstruction = loop {
        rounds += 1;
        assert!(rounds < 200, "the rounds do not end");
        let mut absent_box = Known::new(functions.clone());
        absent_box.present = Some(present.clone());
        let mut log = FileProbeLog::new(&dir, [0x41; 32], functions.len()).unwrap();
        match reconstruct_univariate(&&absent_box, &&verifier, &options(), Some(&mut log)) {
            Ok(found) => break found,
            Err(ReconstructionError::Absent { wanted }) => {
                assert!(!wanted.is_empty());
                for (prime, points) in wanted {
                    let at = <&Known as BlackBox>::at_prime(&&truth, prime).unwrap();
                    let records: Vec<(u64, Option<Vec<u64>>)> = points
                        .iter()
                        .zip(at.probe(&points))
                        .map(|(&x, value)| (x, value.ok()))
                        .collect();
                    log.record(prime, &records).unwrap();
                    present.extend(points.iter().map(|&x| (prime, x)));
                }
            }
            Err(other) => panic!("{other:?}"),
        }
    };
    assert_eq!(found.functions, direct.functions);
    eprintln!("absent protocol: {rounds} rounds");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A resource budget stops the call between two rounds, after the round is
/// logged; the resumed call continues from the log.
#[test]
fn a_resource_budget_stops_between_rounds() {
    let functions = ibp_like();
    let dir = scratch("budget");
    let key = [0x52; 32];
    let first = Known::new(functions.clone());
    let budget = crate::resources::ResourceBudget::new(crate::resources::ResourceLimits {
        max_elapsed: Some(Duration::ZERO),
        ..Default::default()
    });
    let mut log = FileProbeLog::new(&dir, key, functions.len()).unwrap();
    let stopped =
        budget.run(|| reconstruct_univariate(&&first, &&first, &options(), Some(&mut log)));
    assert!(
        matches!(stopped, Err(ReconstructionError::Resources(_))),
        "{stopped:?}"
    );
    let written = log.written;
    assert_eq!(written, first.probed().len());
    assert!(written > 0 && written <= options().bunch * options().parallel_bunches);
    drop(log);
    let second = Known::new(functions.clone());
    let mut log = FileProbeLog::new(&dir, key, functions.len()).unwrap();
    let resumed = reconstruct_univariate(&&second, &&second, &options(), Some(&mut log)).unwrap();
    assert_eq!(resumed.functions, functions);
    assert_eq!(log.loaded, written);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The black box's probes come in rounds of `bunch * parallel_bunches` points
/// at most, also at the first prime (the reconstruction reads ahead there),
/// and the result does not depend on the rounds.
#[test]
fn rounds_do_not_change_the_result() {
    let functions = ibp_like();
    let mut results = Vec::new();
    for (bunch, parallel) in [(1, 1), (3, 1), (8, 4)] {
        let black_box = Known::new(functions.clone());
        let options = UnivariateOptions {
            bunch,
            parallel_bunches: parallel,
            ..Default::default()
        };
        let found = reconstruct_univariate(&&black_box, &&black_box, &options, None).unwrap();
        assert_eq!(found.functions, functions);
        results.push((found.report.batches, black_box.probed().len()));
    }
    eprintln!("(batches, probes) per rounds: {results:?}");
    // Reading ahead makes fewer, larger batches.
    assert!(results[2].0 < results[0].0, "{results:?}");
}

#[test]
fn image_and_check_primes_are_symbolicas() {
    let images = image_primes(3);
    assert!(images.windows(2).all(|w| w[0] < w[1]));
    assert!(images[0] > 1 << 61 && images[2] < 1 << 62);
    let checks = check_primes(2);
    assert!(checks[0] > 1 << 62);
    // The fresh primes (FireFly's list, descending below 2^62) never meet them
    // in practice: the first 64 of each are apart.
    let fresh: BTreeSet<u64> = reconstruction_primes(64).into_iter().collect();
    assert!(image_primes(64).iter().all(|p| !fresh.contains(p)));
}
