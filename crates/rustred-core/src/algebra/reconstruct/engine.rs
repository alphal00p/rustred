//! Univariate reconstruction on Symbolica's black-box reconstructor.
//!
//! [`reconstruct_univariate`] reconstructs every function of a RustRed
//! [`BlackBox`] with `RationalPolynomial::reconstructor` (Symbolica community,
//! `poly::reconstruction`): `BalancedZippel` over Q, one probe of the black box
//! per point for all functions (`reconstruct_multiple`), the images modulo the
//! consecutive primes above `2^61` ([`image_primes`]) and Symbolica's own checks
//! of every candidate modulo primes above `2^62` ([`check_primes`]).
//!
//! What RustRed adds around it:
//!
//! - **The black box** ([`BlackBox`], [`PrimeBlackBox`]) is wrapped with
//!   Symbolica's `BlackBox::batched`, so it needs no `Clone`: every batch of
//!   points is probed in rounds of `bunch * parallel_bunches` points, `bunch`
//!   points per [`PrimeBlackBox::probe`] call, the calls of a round in
//!   parallel (Rayon). A [`ProbeFailure`] is an unusable point; a prime that
//!   [`BlackBox::at_prime`] refuses is an unusable prime. Every round is
//!   followed by [`crate::resources::checkpoint`], so a resource budget stops
//!   the call between rounds ([`ReconstructionError::Resources`]).
//! - **Checkpoints**: every round is appended to the [`ProbeLog`] before the
//!   next one is probed, and a later call replays the log
//!   (`Reconstructor::replay`): the points it holds never reach the black box
//!   again. Symbolica's sample points follow from the seed, the prime and their
//!   role, so the same settings ask for the same points, and a resumed call
//!   makes no probe that the log has.
//! - **Hints**: [`UnivariateOptions::denominator_hints`] and
//!   [`UnivariateOptions::output_denominator_hints`] go to `denominator_hint` /
//!   `output_denominator_hint`. With [`UnivariateOptions::split_denominators`]
//!   the linear factors with small rational roots ([`super::factors`]) of every
//!   function's denominator are learned from its image modulo the first image
//!   prime (a reconstruction over `Z_p` with the same seed, whose probes the
//!   reconstruction over Q replays) and passed as hints of that function.
//! - **Leave one prime out**: a corrupted image (a fault of the black box at one
//!   prime) makes Symbolica's lifting fail, at the prime limit, for the
//!   functions it touches. Those are reconstructed again with each image prime
//!   in turn declared unusable (a replayed `unusable_prime` sample), the other
//!   probes replayed.
//! - **Fresh-prime verification**, the authority as before: every function is
//!   compared with `verifier` at `verify_points` fresh points of a fresh prime
//!   that no reconstruction used, from the caller's prime list
//!   ([`UnivariateOptions::primes`]) or [`reconstruction_primes`]. Failed
//!   functions are reconstructed again with another seed, up to
//!   `max_verifications` rounds.
//!
//! FireFly's settings without a counterpart are ignored: `confirmations` and
//! `check_points` (Symbolica terminates and checks its interpolations itself),
//! `carry_denominators` and `groups` (Symbolica's later primes reuse the
//! support and the stable coefficients of the earlier ones, and remove
//! confirmed univariate factors). `max_primes` bounds the image primes:
//! Symbolica's limit, which also counts its check primes, is twice it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use rand::Rng;
use rayon::prelude::*;
use symbolica::domains::RingOps;
use symbolica::domains::finite_field::{
    FiniteFieldCore, FiniteFieldElement, PrimeIteratorU64, Zp64,
};
use symbolica::domains::integer::{Integer, IntegerRing, Z};
use symbolica::domains::rational::Rational;
use symbolica::domains::rational_polynomial::RationalPolynomial;
use symbolica::poly::PolyVariable;
use symbolica::poly::polynomial::MultivariatePolynomial;
use symbolica::poly::reconstruction::{
    Batch, BlackBox as SymbolicaBlackBox, Lookahead, OracleValue,
    ReconstructionError as SymbolicaError, ReconstructionMethod, ReconstructionOutput,
    ReconstructionStats, Reconstructor, ReplaySample,
};
use symbolica::prelude::Ring;

use super::Zp;
use super::driver::{
    BlackBox, PrimeBlackBox, PrimeReport, ProbeFailure, ProbeLog, ProbeResult, Reconstruction,
    ReconstructionError, ReconstructionReport, UnivariateOptions, VerificationReport, prime_rng,
    reconstruction_primes, validate,
};
use super::factors;
use super::poly::horner;
use super::rational::{RationalFunction, rational_image};

/// Symbolica's image primes start above this bound.
const IMAGE_PRIME_START: u64 = 1 << 61;
/// Symbolica's check primes start above this bound.
const CHECK_PRIME_START: u64 = 1 << 62;
/// Salt of the fresh verification points (as in FireFly's driver).
const VERIFY_SALT: u64 = 0x7665_7269_6679;
/// Unusable image primes in a row after which Symbolica gives up
/// (`MAX_CONSECUTIVE_UNUSABLE_PRIMES`).
const UNUSABLE_IN_A_ROW: usize = symbolica::poly::reconstruction::MAX_CONSECUTIVE_UNUSABLE_PRIMES;

/// The first `count` image primes of the reconstruction: the consecutive primes
/// above `2^61`, in order (Symbolica's `BalancedZippel` over Q).
pub fn image_primes(count: usize) -> Vec<u64> {
    PrimeIteratorU64::new(IMAGE_PRIME_START)
        .take_while(|&prime| prime < CHECK_PRIME_START)
        .take(count)
        .collect()
}

/// The first `count` primes at which Symbolica checks its candidates: the
/// consecutive primes above `2^62`, in order.
pub fn check_primes(count: usize) -> Vec<u64> {
    PrimeIteratorU64::new(CHECK_PRIME_START)
        .take(count)
        .collect()
}

/// A factor that may divide the denominators: the polynomial with integer
/// `coefficients` (from degree zero) to the power `power` (see
/// [`UnivariateOptions::denominator_hints`]). A wrong hint costs probes, never
/// a wrong result.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DenominatorHint {
    pub coefficients: Vec<Integer>,
    pub power: usize,
}

impl DenominatorHint {
    /// `(denominator x - numerator)^power`, the linear factor of the root
    /// `numerator / denominator`.
    pub fn root(numerator: i64, denominator: i64, power: usize) -> Self {
        Self {
            coefficients: vec![Integer::from(-numerator), Integer::from(denominator)],
            power,
        }
    }

    fn polynomial(
        &self,
        variables: &Arc<Vec<PolyVariable>>,
    ) -> MultivariatePolynomial<IntegerRing, u16> {
        let mut polynomial =
            MultivariatePolynomial::new(&Z, Some(self.coefficients.len()), variables.clone());
        for (degree, coefficient) in self.coefficients.iter().enumerate() {
            if !coefficient.is_zero() {
                polynomial.append_monomial(coefficient.clone(), &[degree as u16]);
            }
        }
        polynomial
    }

    /// Symbolica refuses a hint of power zero or of degree zero.
    fn usable(&self) -> bool {
        self.power > 0 && self.coefficients.iter().skip(1).any(|c| !c.is_zero())
    }
}

/// What stops a Symbolica call from inside the black box.
#[derive(Debug)]
enum Stop {
    /// The black box answered [`ProbeFailure::ABSENT`].
    Absent,
    Contract(String),
    Log(String),
    Resources(crate::resources::ResourceLimitError),
    Budget {
        prime: u64,
        points: usize,
    },
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Absent => write!(f, "absent values"),
            Self::Contract(message) => write!(f, "black-box contract: {message}"),
            Self::Log(message) => write!(f, "probe log: {message}"),
            Self::Resources(error) => write!(f, "{error}"),
            Self::Budget { prime, points } => write!(f, "{points} points at prime {prime}"),
        }
    }
}

/// Records of one prime: the point and its values (`None`: a failed point).
type Records = HashMap<u64, Option<Vec<u64>>>;

/// Everything one [`reconstruct_univariate`] call has seen and done.
struct Run<'l> {
    outputs: usize,
    log: Option<&'l mut dyn ProbeLog>,
    /// Records per prime: loaded from the log or probed.
    known: HashMap<u64, Records>,
    /// Primes whose log is loaded, with the number of records it had.
    loaded: BTreeMap<u64, (usize, usize)>,
    /// Statistics per prime, in the order of first use.
    reports: Vec<PrimeReport>,
    /// Primes that a Symbolica call used (images and checks).
    used: BTreeSet<u64>,
    /// Primes that the black box refused.
    skipped: BTreeSet<u64>,
    /// Absent points per prime (see [`ProbeFailure::ABSENT`]).
    absent: BTreeMap<u64, Vec<u64>>,
    /// Points that this call gave to the black box, per prime (the budget).
    probed: HashMap<u64, usize>,
    probe_seconds: f64,
    totals: Totals,
}

/// Sums over the Symbolica calls.
#[derive(Default)]
struct Totals {
    calls: usize,
    probes: usize,
    replayed: usize,
    unused_replay: usize,
    batches: usize,
    support_resets: usize,
}

impl Run<'_> {
    fn report_of(&mut self, prime: u64) -> &mut PrimeReport {
        let index = match self.reports.iter().position(|report| report.prime == prime) {
            Some(index) => index,
            None => {
                self.reports.push(PrimeReport {
                    prime,
                    ..Default::default()
                });
                self.reports.len() - 1
            }
        };
        &mut self.reports[index]
    }

    /// Load the log of `prime`, once.
    fn load(&mut self, prime: u64) -> Result<(), ReconstructionError> {
        if self.loaded.contains_key(&prime) {
            return Ok(());
        }
        let records = match self.log.as_deref_mut() {
            Some(log) => log
                .load(prime)
                .map_err(|error| ReconstructionError::Log(error.to_string()))?,
            None => Vec::new(),
        };
        let outputs = self.outputs;
        if let Some((x, _)) = records.iter().find(|(x, values)| {
            *x == 0
                || *x >= prime
                || values
                    .as_ref()
                    .is_some_and(|v| v.len() != outputs || v.iter().any(|&v| v >= prime))
        }) {
            return Err(ReconstructionError::Log(format!(
                "a record at prime {prime} (point {x}) does not fit {outputs} outputs"
            )));
        }
        let good = records
            .iter()
            .filter(|(_, values)| values.is_some())
            .count();
        self.loaded.insert(prime, (records.len(), good));
        self.known.entry(prime).or_default().extend(records);
        Ok(())
    }

    /// The replay samples of the functions `subset` at `primes`; `skip` is
    /// replayed as an unusable prime instead.
    fn samples(&self, primes: &[u64], subset: &[usize], skip: Option<u64>) -> Vec<ReplaySample> {
        let mut samples = Vec::new();
        for &prime in primes {
            if Some(prime) == skip {
                samples.push(ReplaySample::unusable_prime(prime));
                continue;
            }
            let Some(records) = self.known.get(&prime) else {
                continue;
            };
            let mut points: Vec<(&u64, &Option<Vec<u64>>)> = records.iter().collect();
            points.sort_unstable_by_key(|(x, _)| **x);
            for (&x, values) in points {
                let values = values
                    .as_ref()
                    .map(|values| subset.iter().map(|&output| Some(values[output])).collect());
                samples.push(ReplaySample::values(prime, vec![x], values));
            }
        }
        samples
    }

    /// Statistics of a finished Symbolica call: its primes in the order of
    /// their first use (also those that only replayed samples answered).
    fn note(&mut self, stats: &ReconstructionStats, first_report: usize) {
        let mut segment = self.reports.split_off(first_report);
        for &prime in &stats.used_primes {
            self.used.insert(prime);
            if self.reports.iter().any(|report| report.prime == prime) {
                continue;
            }
            let report = match segment.iter().position(|report| report.prime == prime) {
                Some(index) => segment.remove(index),
                None => PrimeReport {
                    prime,
                    ..Default::default()
                },
            };
            self.reports.push(report);
        }
        self.reports.append(&mut segment);
        // Records read from the log count once, at the first call that used
        // their prime.
        for &prime in &stats.used_primes {
            if let Some((records, good)) = self.loaded.get_mut(&prime)
                && *records > 0
            {
                let (records, good) = (std::mem::take(records), std::mem::take(good));
                let report = self.report_of(prime);
                report.points += records;
                report.good_points += good;
                report.replayed += records;
            }
        }
        self.totals.calls += 1;
        self.totals.probes += stats.probes;
        self.totals.replayed += stats.replayed_probes;
        self.totals.unused_replay += stats.unused_replay_samples;
        self.totals.batches += stats.batches;
        self.totals.support_resets += stats.support_resets;
    }
}

type Element = FiniteFieldElement<u64>;
type Answer = Result<OracleValue<Vec<Option<Element>>>, Stop>;

/// The adapter of a call: Symbolica's batches to RustRed probes, logged per
/// round.
struct Adapter<'a, 'l, B: BlackBox> {
    black_box: &'a B,
    options: &'a UnivariateOptions,
    run: &'a mut Run<'l>,
    subset: &'a [usize],
    current: Option<(u64, Option<B::Prime>)>,
    stop: Option<Stop>,
}

impl<B: BlackBox> Adapter<'_, '_, B> {
    fn evaluate(&mut self, batch: &Batch<'_>) -> Vec<Answer> {
        let prime = batch.prime();
        let field = batch.field();
        let xs = batch.residues();
        if self.stop.is_none() && self.current.as_ref().is_none_or(|(p, _)| *p != prime) {
            let at = self.black_box.at_prime(prime);
            if at.is_none() {
                self.run.skipped.insert(prime);
            }
            self.current = Some((prime, at));
            self.run.report_of(prime);
        }
        let Adapter {
            options,
            run,
            subset,
            current,
            stop,
            ..
        } = self;
        let mut answers: Vec<Answer> = Vec::with_capacity(xs.len());
        if stop.is_none() {
            match current {
                Some((_, Some(at))) => probe_rounds(
                    &*at,
                    prime,
                    field,
                    xs,
                    options,
                    run,
                    subset,
                    stop,
                    &mut answers,
                ),
                _ => answers.extend(xs.iter().map(|_| Ok(OracleValue::UnusablePrime))),
            }
        }
        while answers.len() < xs.len() {
            answers.push(Err(Stop::Contract("the call was stopped".into())));
        }
        answers
    }
}

/// Probe the points `xs` of one batch in rounds; push one answer per point.
#[allow(clippy::too_many_arguments)]
fn probe_rounds<P: PrimeBlackBox>(
    at: &P,
    prime: u64,
    field: &Zp64,
    xs: &[u64],
    options: &UnivariateOptions,
    run: &mut Run<'_>,
    subset: &[usize],
    stop: &mut Option<Stop>,
    answers: &mut Vec<Answer>,
) {
    let outputs = run.outputs;
    let bunch = options.bunch.max(1);
    let round = bunch * options.parallel_bunches.max(1);
    for points in xs.chunks(round) {
        let probed = run.probed.entry(prime).or_default();
        *probed += points.len();
        if *probed > options.max_points_per_prime {
            *stop = Some(Stop::Budget {
                prime,
                points: *probed,
            });
            return;
        }
        let started = Instant::now();
        let results: Result<Vec<ProbeResult>, String> = points
            .par_chunks(bunch)
            .map(|chunk| {
                let results = at.probe(chunk);
                if results.len() != chunk.len() {
                    return Err(format!(
                        "{} results for {} points",
                        results.len(),
                        chunk.len()
                    ));
                }
                if let Some(Ok(values)) = results.iter().find(|result| {
                    result.as_ref().is_ok_and(|values| {
                        values.len() != outputs || values.iter().any(|&v| v >= prime)
                    })
                }) {
                    return Err(format!(
                        "{} values for {outputs} outputs, or a value not reduced modulo {prime}",
                        values.len()
                    ));
                }
                Ok(results)
            })
            .collect::<Result<Vec<_>, String>>()
            .map(|chunks| chunks.into_iter().flatten().collect());
        run.probe_seconds += started.elapsed().as_secs_f64();
        let results = match results {
            Ok(results) => results,
            Err(message) => {
                *stop = Some(Stop::Contract(message));
                return;
            }
        };
        let mut records = Vec::with_capacity(points.len());
        let mut absent = Vec::new();
        let report = run.report_of(prime);
        for (&x, result) in points.iter().zip(results) {
            match result {
                Ok(values) => {
                    report.points += 1;
                    report.good_points += 1;
                    answers.push(Ok(OracleValue::Value(
                        subset
                            .iter()
                            .map(|&output| Some(field.to_element(values[output])))
                            .collect(),
                    )));
                    records.push((x, Some(values)));
                }
                Err(failure) if failure == ProbeFailure::ABSENT => {
                    absent.push(x);
                    answers.push(Err(Stop::Absent));
                }
                Err(failure) => {
                    report.points += 1;
                    *report.failures.entry(failure.0.to_string()).or_default() += 1;
                    answers.push(Ok(OracleValue::Unusable));
                    records.push((x, None));
                }
            }
        }
        let absent_here = !absent.is_empty();
        if absent_here {
            run.absent.entry(prime).or_default().extend(absent);
        }
        if !records.is_empty() {
            if let Some(log) = run.log.as_deref_mut()
                && let Err(error) = log.record(prime, &records)
            {
                *stop = Some(Stop::Log(error.to_string()));
                return;
            }
            run.known.entry(prime).or_default().extend(records);
        }
        if absent_here {
            // The rest of the batch is asked for as well: all of it is wanted.
            continue;
        }
        if let Err(error) = crate::resources::checkpoint() {
            *stop = Some(Stop::Resources(error));
            return;
        }
    }
}

fn variables() -> Arc<Vec<PolyVariable>> {
    Arc::new(vec![PolyVariable::Symbol(symbolica::symbol!(
        "rustred_reconstruct_x"
    ))])
}

/// Points read ahead at most: Symbolica's `cores` with
/// `Lookahead::Speculative`, which also sets its lanes (threads that wait while
/// the black box runs).
const MAX_AHEAD: usize = 64;

/// The Symbolica settings common to every call. Where the reconstruction does
/// not know how many points it needs (the univariate interpolation of the
/// first prime), it reads up to one round of probes ahead, so that the black
/// box gets whole rounds there too; elsewhere every batch holds the points
/// that are certainly needed.
fn reconstructor<T: ReconstructionOutput>(
    ring: &T::Ring,
    variables: &Arc<Vec<PolyVariable>>,
    seed: u64,
    options: &UnivariateOptions,
) -> Reconstructor<T> {
    let ahead = (options.bunch.max(1) * options.parallel_bunches.max(1)).min(MAX_AHEAD);
    Reconstructor::<T>::new(ring, variables.clone())
        .method(ReconstructionMethod::BalancedZippel)
        .seed(seed)
        .cores(ahead)
        .lookahead(if ahead > 1 {
            Lookahead::Speculative
        } else {
            Lookahead::Certain
        })
}

/// The error of a call that a stop of the black box or Symbolica ended.
fn call_error(
    error: SymbolicaError<Stop>,
    stop: Option<Stop>,
    run: &Run<'_>,
) -> ReconstructionError {
    match (stop, error) {
        (Some(stop), _) | (None, SymbolicaError::Oracle(stop)) => stop_error(stop, run),
        (None, error) => ReconstructionError::Symbolica(error.to_string()),
    }
}

fn stop_error(stop: Stop, run: &Run<'_>) -> ReconstructionError {
    match stop {
        Stop::Absent => ReconstructionError::Absent {
            wanted: run
                .absent
                .iter()
                .map(|(&prime, points)| (prime, points.clone()))
                .collect(),
        },
        Stop::Contract(message) => ReconstructionError::BlackBox(message),
        Stop::Log(message) => ReconstructionError::Log(message),
        Stop::Resources(error) => ReconstructionError::Resources(error),
        Stop::Budget { prime, points } => ReconstructionError::PointBudget { prime, points },
    }
}

/// Results of one reconstruction over Q.
struct Call {
    results: Vec<Result<RationalFunction, SymbolicaError>>,
    stats: ReconstructionStats,
    output_stats: Vec<ReconstructionStats>,
}

/// Reconstruct the functions `subset` of `black_box` over Q.
#[allow(clippy::too_many_arguments)]
fn over_q<B: BlackBox>(
    black_box: &B,
    options: &UnivariateOptions,
    run: &mut Run<'_>,
    subset: &[usize],
    seed: u64,
    skip: Option<u64>,
    max_primes: usize,
    hints: &BTreeMap<usize, Vec<DenominatorHint>>,
) -> Result<Call, ReconstructionError> {
    let variables = variables();
    // The primes this call can reach (at most `max_primes` in all), with
    // their logs.
    let primes: Vec<u64> = image_primes(max_primes + UNUSABLE_IN_A_ROW)
        .into_iter()
        .chain(check_primes(max_primes + UNUSABLE_IN_A_ROW))
        .collect();
    for &prime in &primes {
        run.load(prime)?;
    }
    let samples = run.samples(&primes, subset, skip);
    let accepted: Arc<Mutex<BTreeMap<u64, usize>>> = Arc::default();
    let progress = accepted.clone();
    let mut reconstructor =
        reconstructor::<RationalPolynomial<IntegerRing, u16>>(&Z, &variables, seed, options)
            .max_primes(max_primes.max(2))
            .replay(samples)
            .on_progress(move |report| {
                if let Some(prime) = report.prime() {
                    let finished = report.finished().filter(|(_, r)| r.is_ok()).count();
                    *progress
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .entry(prime)
                        .or_default() += finished;
                }
                ControlFlow::Continue(())
            });
    for hint in options
        .denominator_hints
        .iter()
        .filter(|hint| hint.usable())
    {
        reconstructor = reconstructor.denominator_hint(hint.polynomial(&variables), hint.power);
    }
    for (position, output) in subset.iter().enumerate() {
        for hint in hints.get(output).into_iter().flatten() {
            if hint.usable() {
                reconstructor = reconstructor.output_denominator_hint(
                    position,
                    hint.polynomial(&variables),
                    hint.power,
                );
            }
        }
    }
    let first_report = run.reports.len();
    let mut adapter = Adapter {
        black_box,
        options,
        run,
        subset,
        current: None,
        stop: None,
    };
    let outcome =
        reconstructor.reconstruct_multiple(SymbolicaBlackBox::batched(|batch: &Batch<'_>| {
            adapter.evaluate(batch)
        }));
    let stop = adapter.stop.take();
    let stats = reconstructor.stats().clone();
    run.note(&stats, first_report);
    for (&prime, &count) in accepted
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
    {
        run.report_of(prime).accepted += count;
    }
    let results = match outcome {
        Ok(results) => results,
        Err(error) => return Err(call_error(error, stop, run)),
    };
    if let Some(stop) = stop {
        return Err(stop_error(stop, run));
    }
    Ok(Call {
        results: results
            .into_iter()
            .map(|result| result.map(|function| to_function(&function)))
            .collect(),
        stats,
        output_stats: reconstructor.output_stats().to_vec(),
    })
}

/// The linear factors with small rational roots of the denominators of
/// `subset`, from their images modulo the first image prime that the black box
/// accepts (a reconstruction over `Z_p` with the same seed: the reconstruction
/// over Q that follows replays its probes at that prime).
fn learn_hints<B: BlackBox>(
    black_box: &B,
    options: &UnivariateOptions,
    run: &mut Run<'_>,
    subset: &[usize],
    seed: u64,
) -> Result<BTreeMap<usize, Vec<DenominatorHint>>, ReconstructionError> {
    let variables = variables();
    for prime in image_primes(UNUSABLE_IN_A_ROW) {
        run.load(prime)?;
        let field = Zp64::new(prime);
        let samples = run.samples(&[prime], subset, None);
        let mut reconstructor =
            reconstructor::<RationalPolynomial<Zp64, u16>>(&field, &variables, seed, options)
                .replay(samples);
        let first_report = run.reports.len();
        let mut adapter = Adapter {
            black_box,
            options,
            run,
            subset,
            current: None,
            stop: None,
        };
        let outcome =
            reconstructor.reconstruct_multiple(SymbolicaBlackBox::batched(|batch: &Batch<'_>| {
                adapter.evaluate(batch)
            }));
        let stop = adapter.stop.take();
        let stats = reconstructor.stats().clone();
        run.note(&stats, first_report);
        let results = match outcome {
            Err(SymbolicaError::UnusablePrime) if stop.is_none() => continue,
            Err(error) => return Err(call_error(error, stop, run)),
            Ok(results) => results,
        };
        if let Some(stop) = stop {
            return Err(stop_error(stop, run));
        }
        let mut hints = BTreeMap::new();
        for (&output, result) in subset.iter().zip(results) {
            let Ok(function) = result else {
                continue;
            };
            let denominator = &function.denominator;
            let mut dense = vec![field.zero(); usize::from(denominator.degree(0)) + 1];
            for monomial in denominator {
                dense[usize::from(monomial.exponents[0])] = *monomial.coefficient;
            }
            let roots: Vec<DenominatorHint> = factors::small_roots(&field, &dense)
                .into_iter()
                .map(|root| {
                    DenominatorHint::root(root.numerator, root.denominator, root.multiplicity)
                })
                .collect();
            if !roots.is_empty() {
                hints.insert(output, roots);
            }
        }
        return Ok(hints);
    }
    Ok(BTreeMap::new())
}

/// The function over Q in RustRed's normal form: dense from degree zero, the
/// lowest nonzero coefficient of the denominator one.
fn to_function(function: &RationalPolynomial<IntegerRing, u16>) -> RationalFunction {
    if function.numerator.is_zero() {
        return RationalFunction::zero();
    }
    let dense = |polynomial: &MultivariatePolynomial<IntegerRing, u16>| {
        let mut dense = vec![Integer::zero(); usize::from(polynomial.degree(0)) + 1];
        for monomial in polynomial {
            dense[usize::from(monomial.exponents[0])] = monomial.coefficient.clone();
        }
        dense
    };
    let numerator = dense(&function.numerator);
    let denominator = dense(&function.denominator);
    let low = Rational::from(
        denominator
            .iter()
            .find(|c| !c.is_zero())
            .cloned()
            .expect("a nonzero denominator"),
    );
    let scale = |values: Vec<Integer>| -> Vec<Rational> {
        values
            .into_iter()
            .map(|value| &Rational::from(value) / &low)
            .collect()
    };
    RationalFunction {
        numerator: scale(numerator),
        denominator: scale(denominator),
    }
}

/// Compare every function with `verifier` at fresh points of the next fresh
/// prime. Returns the failed functions.
fn verify<V: BlackBox>(
    verifier: &V,
    functions: &[RationalFunction],
    options: &UnivariateOptions,
    stream: &mut impl Iterator<Item = u64>,
    run: &Run<'_>,
    report: &mut ReconstructionReport,
) -> Result<Vec<bool>, ReconstructionError> {
    let started = Instant::now();
    let outputs = functions.len();
    let mut chosen = None;
    for prime in stream.by_ref() {
        if run.used.contains(&prime) {
            continue;
        }
        let field = Zp64::new(prime);
        if functions
            .iter()
            .any(|function| function.image(&field).is_none())
        {
            report.skipped_primes.push(prime);
            continue;
        }
        match verifier.at_prime(prime) {
            Some(at) => {
                chosen = Some((prime, at));
                break;
            }
            None => report.skipped_primes.push(prime),
        }
    }
    let Some((prime, at)) = chosen else {
        return Err(ReconstructionError::OutOfPrimes {
            open: 0,
            primes: run.used.len(),
        });
    };
    let field = Zp64::new(prime);
    let images: Vec<(Vec<Zp>, Vec<Zp>)> = functions
        .iter()
        .map(|function| function.image(&field).expect("checked"))
        .collect();
    let mut rng = prime_rng(options.seed, prime, VERIFY_SALT);
    let mut verification = VerificationReport {
        prime,
        ..Default::default()
    };
    let mut failed = vec![false; outputs];
    let mut attempts = 0usize;
    let wanted = options.verify_points.max(1);
    while verification.points < wanted {
        attempts += 1;
        if attempts > 64 * wanted {
            return Err(ReconstructionError::VerificationPoints { prime });
        }
        let x = rng.random_range(1..prime);
        let point = field.to_element(x);
        let mut predicted = Vec::with_capacity(outputs);
        let mut pole = false;
        for (numerator, denominator) in &images {
            match field.try_inv(&horner(&field, denominator, &point)) {
                Some(inverse) => {
                    predicted.push(field.mul(&horner(&field, numerator, &point), &inverse))
                }
                None => {
                    pole = true;
                    break;
                }
            }
        }
        if pole {
            continue;
        }
        let mut results = at.probe(&[x]);
        if results.len() != 1 {
            return Err(ReconstructionError::BlackBox(format!(
                "the verifier returned {} results for 1 point",
                results.len()
            )));
        }
        let Ok(values) = results.pop().expect("one result") else {
            verification.failed_points += 1;
            continue;
        };
        if values.len() != outputs {
            return Err(ReconstructionError::BlackBox(format!(
                "the verifier returned {} values for {outputs} outputs",
                values.len()
            )));
        }
        verification.points += 1;
        for (index, (value, expected)) in values.iter().zip(&predicted).enumerate() {
            if *value != field.from_element(expected) {
                failed[index] = true;
            }
        }
    }
    verification.failed_functions = failed.iter().filter(|&&f| f).count();
    report.verification_seconds += started.elapsed().as_secs_f64();
    report.verifications.push(verification);
    Ok(failed)
}

/// The test hook [`UnivariateOptions::forced_points`]: probed first, at the
/// first image prime that the black box accepts. Returns the points with
/// values, which the result must reproduce.
fn forced_points<B: BlackBox>(
    black_box: &B,
    options: &UnivariateOptions,
    run: &mut Run<'_>,
) -> Result<Vec<(u64, u64, Vec<u64>)>, ReconstructionError> {
    if options.forced_points.is_empty() {
        return Ok(Vec::new());
    }
    for prime in image_primes(UNUSABLE_IN_A_ROW) {
        let Some(at) = black_box.at_prime(prime) else {
            continue;
        };
        let field = Zp64::new(prime);
        let mut xs: Vec<u64> = Vec::new();
        for value in &options.forced_points {
            if let Some(x) = rational_image(value, &field).map(|x| field.from_element(&x))
                && x != 0
                && !xs.contains(&x)
            {
                xs.push(x);
            }
        }
        // Points that the log has are not probed again.
        run.load(prime)?;
        let todo: Vec<u64> = xs
            .iter()
            .copied()
            .filter(|x| {
                !run.known
                    .get(&prime)
                    .is_some_and(|known| known.contains_key(x))
            })
            .collect();
        let mut answers = Vec::new();
        let mut stop = None;
        let all: Vec<usize> = (0..run.outputs).collect();
        run.report_of(prime);
        probe_rounds(
            &at,
            prime,
            &field,
            &todo,
            options,
            run,
            &all,
            &mut stop,
            &mut answers,
        );
        if let Some(stop) = stop {
            return Err(stop_error(stop, run));
        }
        return Ok(xs
            .iter()
            .filter_map(|&x| {
                let values = run.known.get(&prime)?.get(&x)?.clone()?;
                Some((prime, x, values))
            })
            .collect());
    }
    Ok(Vec::new())
}

/// Reconstruct every function of `black_box` as a univariate rational function
/// over Q with Symbolica's reconstructor; verify with `verifier` (which may be
/// `black_box`) at a fresh prime. See the module documentation.
pub fn reconstruct_univariate<B: BlackBox, V: BlackBox>(
    black_box: &B,
    verifier: &V,
    options: &UnivariateOptions,
    log: Option<&mut dyn ProbeLog>,
) -> Result<Reconstruction, ReconstructionError> {
    validate(black_box, verifier, options)?;
    let outputs = black_box.outputs();
    if let Some((output, _)) = options
        .output_denominator_hints
        .iter()
        .find(|(output, _)| *output >= outputs)
    {
        return Err(ReconstructionError::InvalidOptions(format!(
            "a denominator hint of output {output}, of {outputs}"
        )));
    }
    let mut run = Run {
        outputs,
        log,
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
    let mut report = ReconstructionReport {
        functions: outputs,
        ..Default::default()
    };
    let started = Instant::now();
    let given: BTreeMap<usize, Vec<DenominatorHint>> = options
        .output_denominator_hints
        .iter()
        .fold(BTreeMap::new(), |mut map, (output, hint)| {
            map.entry(*output)
                .or_insert_with(Vec::new)
                .push(hint.clone());
            map
        });
    let forced = forced_points(black_box, options, &mut run)?;
    let max_primes = 2 * options.max_primes.max(1);
    let mut stream = {
        let list = options
            .primes
            .clone()
            .unwrap_or_else(|| reconstruction_primes(8 * options.max_verifications.max(1) + 8));
        let mut seen = BTreeSet::new();
        list.into_iter().filter(move |&prime| seen.insert(prime))
    };
    let mut functions: Vec<Option<RationalFunction>> = vec![None; outputs];
    let mut primes_per_function = vec![0usize; outputs];
    let mut open: Vec<usize> = (0..outputs).collect();
    let mut seed = options.seed;
    let mut hinted = 0usize;
    loop {
        if !open.is_empty() {
            let mut hints = given.clone();
            if options.split_denominators {
                for (output, learned) in learn_hints(black_box, options, &mut run, &open, seed)? {
                    hints.entry(output).or_default().extend(learned);
                }
            }
            hinted = open
                .iter()
                .filter(|output| hints.contains_key(output))
                .count();
            let call = over_q(
                black_box, options, &mut run, &open, seed, None, max_primes, &hints,
            )?;
            let mut failing = Vec::new();
            let mut reason = None;
            for (position, result) in call.results.into_iter().enumerate() {
                let output = open[position];
                primes_per_function[output] = call.output_stats[position].primes;
                match result {
                    Ok(function) => functions[output] = Some(function),
                    Err(SymbolicaError::PrimeLimit) => failing.push(output),
                    Err(error) => {
                        reason.get_or_insert_with(|| error.to_string());
                        failing.push(output);
                    }
                }
            }
            // Leave one image prime out, in order, for the functions that the
            // prime limit stopped (a corrupted image keeps their lifting
            // from ever agreeing).
            if reason.is_none() && !failing.is_empty() {
                let images: Vec<u64> = call
                    .stats
                    .used_primes
                    .iter()
                    .copied()
                    .filter(|&prime| prime < CHECK_PRIME_START)
                    .collect();
                let limit = call.stats.used_primes.len() + 2;
                for skip in images {
                    if failing.is_empty() {
                        break;
                    }
                    let retry = over_q(
                        black_box,
                        options,
                        &mut run,
                        &failing,
                        seed,
                        Some(skip),
                        limit,
                        &hints,
                    )?;
                    let mut still = Vec::new();
                    for (position, result) in retry.results.into_iter().enumerate() {
                        let output = failing[position];
                        match result {
                            Ok(function) => {
                                primes_per_function[output] = retry.output_stats[position].primes;
                                functions[output] = Some(function);
                                report.recovered += 1;
                            }
                            Err(_) => still.push(output),
                        }
                    }
                    failing = still;
                }
            }
            if !failing.is_empty() {
                return Err(match reason {
                    Some(reason) => ReconstructionError::Symbolica(format!(
                        "{} functions not reconstructed: {reason}",
                        failing.len()
                    )),
                    None => ReconstructionError::OutOfPrimes {
                        open: failing.len(),
                        primes: run.used.len(),
                    },
                });
            }
        }
        let accepted: Vec<RationalFunction> = functions
            .iter()
            .map(|function| function.clone().expect("reconstructed"))
            .collect();
        let mut failed = verify(verifier, &accepted, options, &mut stream, &run, &mut report)?;
        // The forced points (a test hook) must give the values of the result.
        for (prime, x, values) in &forced {
            let field = Zp64::new(*prime);
            let point = field.to_element(*x);
            for (index, function) in accepted.iter().enumerate() {
                let value = function
                    .evaluate(&field, &point)
                    .map(|v| field.from_element(&v));
                if value != Some(values[index]) {
                    failed[index] = true;
                }
            }
        }
        let failures = failed.iter().filter(|&&f| f).count();
        if failures == 0 {
            break;
        }
        if let Some(last) = report.verifications.last_mut() {
            last.failed_functions = failures;
        }
        if report.verifications.len() >= options.max_verifications {
            return Err(ReconstructionError::Verification {
                rounds: report.verifications.len(),
                failed: failures,
            });
        }
        open = (0..outputs).filter(|&index| failed[index]).collect();
        for &index in &open {
            functions[index] = None;
        }
        // Other points for the functions that failed.
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    }
    let functions: Vec<RationalFunction> = functions
        .into_iter()
        .map(|function| function.expect("verified"))
        .collect();
    for (function, &primes) in functions.iter().zip(&primes_per_function) {
        let (n, d) = function.degrees();
        report.max_numerator_degree = report.max_numerator_degree.max(n);
        report.max_denominator_degree = report.max_denominator_degree.max(d);
        report.max_primes_per_function = report.max_primes_per_function.max(primes);
        if function.is_zero() {
            report.zero_functions += 1;
        }
    }
    report.primes = std::mem::take(&mut run.reports);
    if let Some(first) = report.primes.first_mut() {
        first.open = outputs;
        first.interpolated = outputs;
    }
    let mut skipped: Vec<u64> = run.skipped.iter().copied().collect();
    skipped.append(&mut report.skipped_primes);
    report.skipped_primes = skipped;
    report.known_denominators = hinted;
    report.shape_changes = run.totals.support_resets;
    report.probe_seconds = run.probe_seconds;
    report.reconstruction_seconds =
        (started.elapsed().as_secs_f64() - run.probe_seconds - report.verification_seconds)
            .max(0.0);
    report.probes = run.totals.probes;
    report.replayed_probes = run.totals.replayed;
    report.unused_replay_samples = run.totals.unused_replay;
    report.batches = run.totals.batches;
    report.calls = run.totals.calls;
    Ok(Reconstruction { functions, report })
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
