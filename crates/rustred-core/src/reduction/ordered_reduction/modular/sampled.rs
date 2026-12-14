//! Image source of `ModularSampled`: numeric replays of the recorded trace at
//! sample points, and per-prime Thiele interpolation of every terminal.
//!
//! The terminal key set and the guards are fixed by the single recording
//! pass, so the structure of every image is `()` and only the degrees vary
//! between primes. Sampling is sized by need:
//!
//! - the first usable prime discovers the degrees adaptively: half of
//!   `batch_points` points, then growing the total by a quarter (at least an
//!   eighth of `batch_points`) until every terminal's
//!   interpolation is confirmed by `verification_points` consecutive fresh
//!   points;
//! - every later prime draws exactly the points needed (the most Thiele
//!   nodes of any terminal plus the confirming points), topped up only when
//!   an interpolation did not converge (poles, or a larger degree);
//! - opcount1 S1 (`RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1`, off by default): an
//!   output whose first-prime denominator splits into small rational linear
//!   factors keeps it, and the later primes interpolate only its numerator
//!   (the check points refute a wrong denominator; see [`KnownMode`]);
//! - replay-recon-opt T3 (`RUSTRED_SAMPLED_FREEZE_COEFFS=1`, off by default,
//!   only with S1): before every round the lift hands over the numerator
//!   coefficients it froze (reconstructed twice alike, or within its 32-bit
//!   margin); an output with a kept denominator and frozen coefficients then
//!   solves only its other coefficients and checks the result at
//!   `verification_points` further points (see [`FreezeMode`]), so a prime
//!   draws the most unfrozen coefficients of any output plus the checks;
//! - Option B (`RUSTRED_SAMPLED_FACTOR_REST=1`, off by default, only with T3
//!   and S1): the small irreducible factors of the non-split denominator
//!   parts are learned from the first prime, and while a part still lifts
//!   the later primes interpolate `value x` its known part with prescribed
//!   degrees, and every output with a known denominator part is lifted in
//!   the reduced normalization `f x K_int` (see [`FactorRestMode`]); the
//!   lift also freezes the numerator values a common scalar denominator of
//!   the frozen ones clears (B4, `numerator.rs`) and hands the source Taylor
//!   forms of dense numerators, so that only their unknown middle is
//!   interpolated (B5);
//! - points are split into replay batches of at most `batch_points` (and at
//!   least `MIN_BATCH_POINTS`) so that the batches of a round fill whole
//!   waves of the threads; several primes share a round only when one prime's
//!   points cannot occupy the threads;
//! - memlow3: with a bound on the points in flight (`ModularCommon::
//!   replay_points` / `replay_memory_mb`), the batches running together
//!   never hold more points than the bound: a round is cut into batches
//!   narrow enough for the threads to share the bound, at most `bound /
//!   width` of them run at once, and a round takes only the primes those
//!   lanes can occupy;
//! - a verification prime replays `verification_points` fresh points and
//!   evaluates every candidate there.
//!
//! The points of a prime come from a generator seeded by the prime, and their
//! order of use never depends on the batching, so images and statistics
//! (except replay timings and speculative images) are independent of the
//! thread count.
//!
//! With S1 on that holds for the images only up to a false early termination,
//! and not for the points per prime. A kept denominator refuted at a prime is
//! dropped for the primes of LATER calls only (the primes of one call share
//! the state they started with), so how the primes share a round, which
//! follows the threads (`round_capacity`), decides at which primes an output
//! still interpolates its numerator alone. Each way gives the same reduced
//! image unless an interpolation stops on a wrong interpolant, which needs
//! `verification_points` consecutive fresh points to agree by chance (about
//! (degree / p)^2 ~ 1e-33 with two checks, as for Thiele alone; the lift's
//! verification primes check the candidates again). So with S1 the rows are
//! independent of the thread count with probability about 1 - 1e-33, while
//! `points_per_prime` and `points_replayed` can move with it: a gate for S1
//! compares rows, not statistics.
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use super::compose::{PrimeProgram, Program};

use rand::{Rng, SeedableRng, rngs::StdRng};
use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
use symbolica::domains::{Field, Ring, RingOps};
use symbolica::interpolation::{NewtonInterpolator, ThieleInterpolator, ThieleStatus};
use symbolica::poly::univariate::UnivariatePolynomial;

use symbolica::prelude::{Integer, Rational};

use super::executor::Executor;
use super::field::{self, Fe, Poly};
use super::lift::{
    Candidate, Frozen, ImageSource, NumeratorReuse, PrimeImages, Verification, image_from,
};
use super::numerator::Taylor;
use super::replay::{ReplayBatch, ReplayError, replay};
use super::{ModularStatistics, Trace, error};
use crate::reduction::ReductionError;
use crate::reduction::ordered_reduction::arithmetic::SampledOptions;

/// Incremental univariate Thiele interpolation over one prime field: Symbolica's
/// streaming [`ThieleInterpolator`] (division-free continued-fraction updates
/// over the prime, one inversion at the end), fed with the samples of a prime
/// in order.
///
/// A sample that agrees with the current convergent counts as a check; after
/// `required` consecutive agreeing fresh samples the interpolator also checks
/// every earlier sample (no pole of the candidate at an earlier point, every
/// earlier agreement still holds) and returns the coprime numerator over the
/// monic denominator. A disagreeing sample extends the continued fraction (a
/// node); a singular update is skipped (as the reciprocal differences skipped
/// a zero denominator) and resets the checks.
pub(super) struct Thiele {
    interpolator: Option<ThieleInterpolator<Zp64>>,
    /// The samples that extended the continued fraction (the need of the
    /// function at a later prime is these plus the checks).
    nodes: usize,
    consumed: usize,
    pub(super) result: Option<(Poly, Poly)>,
}

impl Thiele {
    pub(super) fn new(_f: &Zp64) -> Self {
        Self {
            interpolator: None,
            nodes: 0,
            consumed: 0,
            result: None,
        }
    }

    /// Consume new samples; true once `required` consecutive fresh samples
    /// agree with the current convergent (and it passes the final check).
    pub(super) fn feed(&mut self, f: &Zp64, xs: &[Fe], ys: &[Fe], required: usize) -> bool {
        if self.result.is_some() {
            return true;
        }
        // At least one agreement, as before (a check counted before the test).
        let required = required.max(1);
        let interpolator = self
            .interpolator
            .get_or_insert_with(|| ThieleInterpolator::with_verification_points(f, required));
        while self.consumed < xs.len() {
            let (x, y) = (xs[self.consumed], ys[self.consumed]);
            self.consumed += 1;
            match interpolator.try_push(x, y) {
                Ok(ThieleStatus::Done) => {
                    let (numerator, denominator) =
                        interpolator.result().expect("a verified result");
                    self.result = Some((numerator.to_vec(), denominator.to_vec()));
                    return true;
                }
                // An update resets the checks: a new node.
                Ok(_) if interpolator.samples_needed() == required => self.nodes += 1,
                // An agreement short of `required`, or an unlucky sample (a
                // repeated point cannot occur: the points of a prime are
                // distinct; a singular update or a failed final check).
                Ok(_) | Err(_) => {}
            }
        }
        false
    }
}

/// opcount1 S1: `RUSTRED_SAMPLED_KNOWN_DENOMINATOR` (off by default), how the
/// primes after the first one interpolate the outputs.
///
/// The final denominators of the five-loop propagator rows are products of
/// linear factors `(a d - b)` with small integers (measured on the M1 calls:
/// coefficients of at most 5 bits, 21-27 distinct factors per call). With the
/// switch on, an output whose monic denominator at the first prime splits into
/// such factors (roots `b / a` with `|b|, a <= KNOWN_ROOT_HEIGHT`) keeps that
/// denominator over Q; a later prime then interpolates only the polynomial
/// `value x denominator` (Newton, at most the first prime's numerator degree
/// plus one nodes) under Thiele's stopping rule (`verification_points`
/// consecutive fresh points agree). A point that disagrees after the allowed
/// nodes refutes the kept denominator: that output is interpolated by Thiele
/// on all the prime's points (topped up to its first-prime need) and keeps no
/// denominator for the later primes. The image is reduced like Thiele's
/// (coprime, monic denominator), so the images, the lift and the rows are the
/// same; only the points per prime change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KnownMode {
    /// Thiele interpolation at every prime (the default; unset or `0`).
    Off,
    /// `1`: keep the denominators that split (see above).
    On,
    /// `mutate` (test hook): as `On`, with every kept denominator of a nonzero
    /// output made wrong (its first root moved by one, or a factor `d - 1`
    /// added); every such output must fall back and the rows stay the same.
    Mutate,
}

impl KnownMode {
    fn from_env() -> Result<Self, String> {
        #[cfg(test)]
        if let Some(value) = KNOWN_TEST.with(std::cell::Cell::get) {
            return Self::parse(Some(value));
        }
        Self::parse(
            std::env::var("RUSTRED_SAMPLED_KNOWN_DENOMINATOR")
                .ok()
                .as_deref(),
        )
    }

    fn parse(value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("" | "0") => Ok(Self::Off),
            Some("1") => Ok(Self::On),
            Some("mutate") => Ok(Self::Mutate),
            Some(other) => Err(format!(
                "RUSTRED_SAMPLED_KNOWN_DENOMINATOR={other:?}: expected 0, 1 or mutate"
            )),
        }
    }
}

/// Largest `|b|` and `a` of a kept root `b / a` (S1).
const KNOWN_ROOT_HEIGHT: u64 = 64;

/// replay-recon-opt T3: `RUSTRED_SAMPLED_FREEZE_COEFFS` (off by default; needs
/// S1, `RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1`, else refused).
///
/// Before every round of the lift ([`ImageSource::learn`]) the source learns
/// the numerator coefficients of the leading group that the lift froze (their
/// maximal-quotient reconstruction repeated, or lies within `|num| * den <
/// modulus / 2^32`). At a later prime an output with a kept denominator `D`
/// whose numerator has `U` unfrozen coefficients (of degrees `e_1..e_U`)
/// subtracts the frozen part `sum c_k x^k` from `value x D` at its first `U`
/// good points and solves for the `U` others (a generalized Vandermonde system
/// over the prime), then checks the whole numerator at the next
/// `verification_points` points. Any disagreement (or a singular system)
/// refutes the frozen values: the output is interpolated by S1's Newton on all
/// the prime's points (topped up to its S1 need) and is never frozen again
/// (from the next call on). The image is reduced as S1's and Thiele's, so the
/// images and rows are the same; a prime draws `max_t U_t + checks` points
/// instead of S1's `max_t (numerator degree + 1) + checks` (outputs without a
/// kept denominator keep their own need). A wrong frozen value survives the
/// checks only if the true and the frozen numerators agree at every check
/// point (about `(degree / p)^checks`), as for S1 and Thiele; the lift's
/// verification primes check the rows again.
///
/// Frozen denominators (T3b, part of `1`): an output WITHOUT a kept
/// denominator (its first-prime denominator does not split into small
/// rational roots, e.g. an irreducible quadratic factor) whose monic
/// denominator the lift froze whole (every non-leading coefficient, with the
/// lift's degrees) is interpolated at a later prime as with S1, the frozen
/// denominator taking the kept one's place: Newton on `value x D` limited to
/// the lift's numerator degree plus one nodes, or, with frozen numerator
/// coefficients too, the solve above. A refutation falls back as for S1
/// (frozen solve -> Newton -> Thiele on all the prime's points, topped up to
/// the first prime's need) and the output is never frozen again.
///
/// Lifted non-split parts (T3c, part of `1`): the first-prime denominator of
/// an output that S1 does not keep is its small rational roots times a monic
/// rest `R` (the product of its irreducible factors of degree >= 2 and of
/// its large roots, usually a few shared factors of small height). The source
/// lifts `R` over Q from the images of the primes it interpolates, as its
/// square-free parts `R = prod_j s_j^j` (Yun's decomposition modulo each
/// prime, which must show the first prime's pattern; CRT of the non-leading
/// coefficients of every `s_j`, maximal-quotient reconstruction accepted
/// only within the lift's 32-bit margin, `|num| * den < M / 2^32`); from then on
/// the output is kept as with S1, its denominator the small roots times `R`
/// (refuted as S1's, then never kept again). The expanded denominator the
/// lift freezes (T3b) has the height of the whole product and freezes late;
/// the square-free parts of `R` reconstruct after a few primes (the real
/// five-loop rows: one to three). Shards never freeze
/// (they draw S1's points: a sharded store holds every point a freezing
/// resume draws).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FreezeMode {
    /// Unset, empty or `0`.
    Off,
    /// `1`.
    On,
    /// `mutate` (test hook): as `On`, with the lowest frozen coefficient of
    /// every frozen output moved by one (of a frozen denominator: its
    /// constant coefficient; a constant one becomes `x + 1`): every such
    /// output must be refuted
    /// and the rows stay the same.
    Mutate,
}

impl FreezeMode {
    fn from_env() -> Result<Self, String> {
        #[cfg(test)]
        if let Some(value) = FREEZE_TEST.with(std::cell::Cell::get) {
            return Self::parse(Some(value));
        }
        Self::parse(std::env::var("RUSTRED_SAMPLED_FREEZE_COEFFS").ok().as_deref())
    }

    fn parse(value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("" | "0") => Ok(Self::Off),
            Some("1") => Ok(Self::On),
            Some("mutate") => Ok(Self::Mutate),
            Some(other) => Err(format!(
                "RUSTRED_SAMPLED_FREEZE_COEFFS={other:?}: expected 0, 1 or mutate"
            )),
        }
    }

    /// The setting given S1's: a freeze without kept denominators is refused.
    fn with_known(freeze: Result<Self, String>, known: &Result<KnownMode, String>) -> Result<Self, String> {
        match (freeze?, known) {
            (Self::On | Self::Mutate, Ok(KnownMode::Off)) => Err(
                "RUSTRED_SAMPLED_FREEZE_COEFFS needs RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1: frozen \
                 numerator coefficients are used only with a kept denominator (S1)"
                    .to_owned(),
            ),
            (mode, _) => Ok(mode),
        }
    }
}

/// Option B (sym-c140553d-recon): `RUSTRED_SAMPLED_FACTOR_REST` (off by
/// default; needs T3 and S1, `RUSTRED_SAMPLED_FREEZE_COEFFS=1` and
/// `RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1`, else refused). Symbolica's lift of
/// univariate denominator factors (community 3376c46db, `lift_small_factor`)
/// in RustRed's S1 / T3c.
///
/// B1, learned factors: at the first prime every square-free part `s_j` of
/// an output's non-split rest `R` (T3c) is factored modulo the prime. A
/// modular factor is lifted over Q from that prime alone when every
/// coefficient of the monic factor reconstructs (maximal quotient) with
/// `|num| * den < 2^32`; the factors left are recombined in subsets of 2 to
/// 8 factors (pairs first; sym-5a9c-b4b5, Symbolica 7c2d58a22's budgeted
/// search) up to degree 8 (a factor over Q can split modulo the prime). The
/// monic product `K_j` of the lifted ones is kept over Q, and T3c lifts only
/// `s_j / K_j` across the primes (a part whose factors all lift is known
/// after the first prime). At a later prime, a part that `K_j` does not
/// divide refuses that prime's image of the output (it is not absorbed: the
/// output's denominator is then never kept from it). A learned factor is a
/// hypothesis: once `s_j` is complete the output is kept as with S1, and a
/// wrong factor is refuted as a wrong kept denominator (the check points;
/// Thiele from then on); the images and rows are the same, only the points
/// per prime change.
///
/// B2, partly known denominators: while an output's rest still lifts, a
/// later prime interpolates `value x K`, with `K` its known part (S1's roots
/// times every `K_j^j`; positive degree), as `N / R'` (`R'` the part still
/// lifting) with the first prime's degree bounds `(n, m')` prescribed
/// ([`Cauchy`]: Symbolica's Newton interpolant on `n + m' + 1` points and its
/// Cauchy reconstruction `rational_reconstruct_mod_coefficients`, then
/// Thiele's stopping rule). Thiele needs `max(2n, 2m + 1)` nodes for the
/// output and still `max(2n, 2m' + 1)` for `value x K`, so only the
/// prescribed degrees save the `deg K` points. No reconstruction within the
/// bounds, or a disagreeing check, refutes `K` at that prime (Thiele on all
/// the prime's points, as a refuted kept denominator; `K` is not used again
/// for that output); the image is `N / (R' K)` reduced as Thiele's.
///
/// B3, reduced normalization (as Symbolica's `remove_factors`): every output
/// whose first-prime denominator has a known part `K` (the kept denominator
/// of S1 or T3c, or S1's roots times the learned `K_j^j` of a rest still
/// lifting) is lifted as `g = f K_int`, `K_int` the primitive integer
/// multiple of `K` fixed at the first prime: the source hands the lift
/// `reduce(N K_int / D)` at every prime (and checks `value x K_int x den =
/// num` at the verification points), the lift reconstructs `g` (its
/// numerator `lc(K_int) N`, its denominator the unknown part only: far
/// smaller coefficients than the monic `f`) and returns `g / K_int`, the same
/// function in normal form. This is exact for any `K`; a `K` that does not
/// divide a prime's denominator counts as refuted there (its outputs then
/// just need more primes). The frozen values of `g` reach S1 / T3 / T3b in
/// `f`'s normalization (numerator divided by `lc(K_int)`, denominator times
/// the monic `K`); a prime dividing `lc(K_int)` is unusable.
///
/// B4, a frozen scalar denominator (sym-5a9c-b4b5, Symbolica 5a9c11487's
/// `reuse_denominator`; `numerator.rs`): the lift also freezes every
/// numerator value that the lcm `L` of the frozen values' denominators
/// clears within its margin (`|symmetric(r L mod M)| < M / 2^32`), long
/// before maximal-quotient reconstruction of the value would: those values
/// reach T3's solve (fewer unfrozen coefficients per prime) and the lift's
/// candidates (fewer primes). A solve holding such values is checked at the
/// check points as any frozen solve (refuted: the output is never frozen
/// again), and a lift whose candidate a verification prime refutes reuses
/// nothing again.
///
/// B5, a Taylor-shifted dense numerator (Symbolica 5a9c11487's `Taylor`, with
/// 7c2d58a22's mixed Newton centers; `numerator.rs`): for an output with a
/// kept denominator whose lifted numerator (of `g`, over its monic remaining
/// denominator if any) is dense of degree 16 to 512 the lift may hand over a
/// [`Taylor`] form `N(x) = x^power (a_0 + (x - c_0) (a_1 + (x - c_1) (...)))`
/// with the low steps (at small centers) and the high ones (at one center)
/// known: a later prime then
/// interpolates only the middle (`(value x D - offset) / factor` by Newton,
/// see [`ShiftedSolve`]) when it is shorter than the unfrozen coefficients of
/// T3's solve, and checks the numerator at the check points. A refuted form
/// falls back to S1's Newton on all the prime's points and the output gets
/// no form again.
///
/// `mutate` (test hook): as `1`, with every learned product `K_j` made wrong
/// (its constant coefficient moved by one), every known part `K` of B2,
/// every `K_int` of B3, every value B4 supplies and the constant `b_0` of
/// every Taylor form of B5 too: every use must be refuted (a part it does
/// not divide, a kept denominator refuted, a partly known interpolation
/// refuted, a `K_int` not dividing a prime's denominator, a frozen solve
/// holding a B4 value or a shifted solve refuted at the check points) and
/// the rows stay the same. Shards never learn factors (they
/// never freeze).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FactorRestMode {
    /// Unset, empty or `0`.
    Off,
    /// `1`.
    On,
    /// `mutate` (test hook).
    Mutate,
}

impl FactorRestMode {
    fn from_env() -> Result<Self, String> {
        #[cfg(test)]
        if let Some(value) = FACTOR_REST_TEST.with(std::cell::Cell::get) {
            return Self::parse(Some(value));
        }
        Self::parse(std::env::var("RUSTRED_SAMPLED_FACTOR_REST").ok().as_deref())
    }

    fn parse(value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("" | "0") => Ok(Self::Off),
            Some("1") => Ok(Self::On),
            Some("mutate") => Ok(Self::Mutate),
            Some(other) => Err(format!(
                "RUSTRED_SAMPLED_FACTOR_REST={other:?}: expected 0, 1 or mutate"
            )),
        }
    }

    /// The setting given T3's and S1's: learned factors without freezing (or
    /// without kept denominators) are refused.
    fn with_freeze(
        rest: Result<Self, String>,
        freeze: &Result<FreezeMode, String>,
        known: &Result<KnownMode, String>,
    ) -> Result<Self, String> {
        match rest? {
            Self::Off => Ok(Self::Off),
            mode => match (freeze, known) {
                (
                    Ok(FreezeMode::On | FreezeMode::Mutate),
                    Ok(KnownMode::On | KnownMode::Mutate),
                ) => Ok(mode),
                _ => Err(
                    "RUSTRED_SAMPLED_FACTOR_REST needs RUSTRED_SAMPLED_FREEZE_COEFFS=1 and \
                     RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1: learned denominator factors extend the \
                     lifted non-split parts (T3c) and the kept denominators (S1)"
                        .to_owned(),
                ),
            },
        }
    }

    fn on(self) -> bool {
        self != Self::Off
    }

    /// `mutate` corrupts the objects of `stage` (tests may keep the stages
    /// before one honest).
    fn mutates(self, stage: u8) -> bool {
        self == Self::Mutate && stage >= mutated_from()
    }
}

/// Option B: the stages a setting other than `0` runs (1: B1's learned
/// factors, 2: and B2's partly known denominators, 3: and B3's reduced
/// normalization, 4: and B4's frozen scalar denominators, 5: and B5's Taylor
/// forms); tests may stop at an earlier stage.
fn factor_stages() -> u8 {
    #[cfg(test)]
    if let Some(stages) = FACTOR_STAGES_TEST.with(std::cell::Cell::get) {
        return stages;
    }
    5
}

/// Option B: the first stage `mutate` corrupts (1 = every stage); tests may
/// keep the stages before one honest.
fn mutated_from() -> u8 {
    #[cfg(test)]
    if let Some(stage) = FACTOR_MUTATE_FROM_TEST.with(std::cell::Cell::get) {
        return stage;
    }
    1
}

/// Option B (B3): the normalization of an output's images, fixed at the
/// first prime: `K_int`, a primitive polynomial over Z (ascending, positive
/// leading coefficient) of positive degree; the lift reconstructs `f K_int`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Scale {
    k: Vec<Integer>,
}

impl Scale {
    /// The primitive integer multiple of the monic `known` over Q (`None`
    /// for a constant).
    fn of(known: &[Rational]) -> Option<Self> {
        if known.len() <= 1 {
            return None;
        }
        let mut lcm = Integer::one();
        for c in known {
            lcm = lcm.lcm(c.denominator_ref());
        }
        let mut k: Vec<Integer> = known
            .iter()
            .map(|c| c.numerator_ref() * &lcm.quot_rem(c.denominator_ref()).0)
            .collect();
        let mut content = Integer::zero();
        for c in &k {
            content = content.gcd(c);
        }
        if !content.is_one() {
            for c in k.iter_mut() {
                *c = c.quot_rem(&content).0;
            }
        }
        Some(Self { k })
    }

    /// `K_int` modulo `f`; `None` when the prime divides its leading
    /// coefficient.
    fn modulo(&self, f: &Zp64) -> Option<Poly> {
        let k: Poly = self.k.iter().map(|c| field::reduce(f, c)).collect();
        (!f.is_zero(k.last()?)).then_some(k)
    }

    fn lead(&self) -> Rational {
        Rational::from(self.k.last().expect("a scale of positive degree").clone())
    }

    fn degree(&self) -> usize {
        self.k.len() - 1
    }

    /// The monic `K` over Q.
    fn monic(&self) -> Vec<Rational> {
        let lead = self.lead();
        self.k
            .iter()
            .map(|c| &Rational::from(c.clone()) / &lead)
            .collect()
    }
}

/// Option B (B3): the frozen values of an output in `f`'s normalization
/// (`frozen` holds those of the lifted `g = f K_int`): numerator values
/// divided by `lc(K_int)`, the frozen monic denominator `R'` (when whole)
/// times the monic `K`; degrees `(n, d + deg K)`.
fn unscale_frozen(
    scale: &Scale,
    frozen: &Frozen<'_>,
) -> (Option<(usize, usize)>, Vec<Option<Rational>>) {
    let Some((numerator, denominator)) = frozen.degrees else {
        return (frozen.degrees, frozen.values.to_vec());
    };
    let degrees = Some((numerator, denominator + scale.degree()));
    let length = numerator + 1 + denominator + scale.degree();
    if frozen.values.len() != numerator + 1 + denominator {
        return (degrees, vec![None; length]);
    }
    let lead = scale.lead();
    let mut values: Vec<Option<Rational>> = frozen.values[..=numerator]
        .iter()
        .map(|value| value.as_ref().map(|r| r / &lead))
        .collect();
    match frozen.values[numerator + 1..]
        .iter()
        .cloned()
        .collect::<Option<Vec<Rational>>>()
    {
        Some(mut lower) => {
            lower.push(Rational::one());
            let mut product = q_mul(&scale.monic(), &lower);
            product.pop();
            values.extend(product.into_iter().map(Some));
        }
        None => values.extend(std::iter::repeat_n(None, denominator + scale.degree())),
    }
    (degrees, values)
}

#[cfg(test)]
thread_local! {
    /// Tests: `RUSTRED_SAMPLED_KNOWN_DENOMINATOR` and
    /// `RUSTRED_SAMPLED_FREEZE_COEFFS` of the sources made on this thread
    /// (the variables are read by every test of the process).
    pub(crate) static KNOWN_TEST: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static FREEZE_TEST: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
    /// Tests: `RUSTRED_SAMPLED_FACTOR_REST` of the sources made on this
    /// thread (Option B).
    pub(crate) static FACTOR_REST_TEST: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
    /// Tests: the Option B stages of the sources made on this thread (`None`:
    /// all of them).
    pub(crate) static FACTOR_STAGES_TEST: std::cell::Cell<Option<u8>> =
        const { std::cell::Cell::new(None) };
    /// Tests: the first Option B stage `mutate` corrupts (`None`: 1, all).
    pub(crate) static FACTOR_MUTATE_FROM_TEST: std::cell::Cell<Option<u8>> =
        const { std::cell::Cell::new(None) };
    /// Tests: B4's frozen solves holding values a frozen scalar denominator
    /// supplied, used and refuted (output-primes).
    pub(crate) static REUSE_SOURCE_COUNTS_TEST: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };
    /// Tests: B5's shifted solves used and refuted (output-primes).
    pub(crate) static TAYLOR_SOURCE_COUNTS_TEST: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };
    /// Tests: Option B's learned factors used and refuted (output-primes) by
    /// the sources of this thread (every stage).
    pub(crate) static FACTOR_COUNTS_TEST: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };
    /// Tests: of those, B2's partly known denominators.
    pub(crate) static PARTIAL_COUNTS_TEST: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };
    /// Tests: of those, B3's scaled images (refuted: `K_int` does not divide
    /// the prime's denominator).
    pub(crate) static SCALE_COUNTS_TEST: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };
    /// Tests: denominators kept (S1), frozen outputs used and refuted (T3)
    /// by the sources of this thread.
    pub(crate) static RECON_COUNTS_TEST: std::cell::Cell<(usize, usize, usize)> =
        const { std::cell::Cell::new((0, 0, 0)) };
    /// Tests: one entry per later-prime call of the T3 sources of this thread.
    pub(crate) static FREEZE_LOG_TEST: std::cell::RefCell<Vec<FreezeRound>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Tests: what one later-prime call of a freezing source did.
#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub(crate) struct FreezeRound {
    pub primes: Vec<u64>,
    /// Most unfrozen numerator coefficients of a frozen output, their total,
    /// and the numerator coefficients of all outputs with a kept denominator.
    pub max_unfrozen: usize,
    pub total_unfrozen: usize,
    pub total_coefficients: usize,
    pub frozen_outputs: usize,
    /// T3b: outputs interpolated with a frozen denominator.
    pub frozen_denominators: usize,
    /// T3c: outputs kept with a lifted non-split part, and still lifting.
    pub lifted_rests: usize,
    pub pending_rests: usize,
    /// Points drawn per prime (before top-ups), and S1's.
    pub needed: usize,
    pub s1_needed: usize,
    /// Frozen outputs used and refuted (summed over the call's primes).
    pub used: usize,
    pub refuted: usize,
}

/// T3: the numerator of an output with a kept denominator (S1) and frozen
/// coefficients: the frozen ones subtracted, the others solved from as many
/// points, then checked (see [`FreezeMode`]).
struct FrozenSolve {
    /// Per numerator degree: the frozen value modulo the prime (`None`:
    /// solved).
    known: Vec<Option<Fe>>,
    /// The solved degrees, ascending.
    unknown: Vec<usize>,
    /// `(x, value x denominator - frozen part)` of the points of the solve.
    rows: Vec<(Fe, Fe)>,
    /// The solved coefficients (degrees `unknown`).
    solution: Option<Vec<Fe>>,
    checks: usize,
    consumed: usize,
    result: Option<Poly>,
}

impl FrozenSolve {
    /// `None` when no value is frozen modulo this prime (a frozen rational
    /// whose denominator the prime divides counts as unfrozen).
    fn new(f: &Zp64, values: &[Option<Rational>], mutate: bool) -> Option<Self> {
        let mut known: Vec<Option<Fe>> = values
            .iter()
            .map(|value| {
                value.as_ref().and_then(|r| {
                    let denominator = field::reduce(f, r.denominator_ref());
                    (!f.is_zero(&denominator))
                        .then(|| f.div(&field::reduce(f, r.numerator_ref()), &denominator))
                })
            })
            .collect();
        if mutate && let Some(first) = known.iter_mut().find_map(Option::as_mut) {
            *first = f.add(&*first, &f.one());
        }
        if known.iter().all(Option::is_none) {
            return None;
        }
        let unknown: Vec<usize> = (0..known.len()).filter(|&k| known[k].is_none()).collect();
        let solution = unknown.is_empty().then(Vec::new);
        Some(Self {
            known,
            unknown,
            rows: vec![],
            solution,
            checks: 0,
            consumed: 0,
            result: None,
        })
    }

    /// `sum_{frozen k} c_k t^k`.
    fn frozen_part(&self, f: &Zp64, t: Fe) -> Fe {
        let mut value = f.zero();
        for c in self.known.iter().rev() {
            value = f.mul(&value, &t);
            if let Some(c) = c {
                value = f.add(&value, c);
            }
        }
        value
    }

    /// `sum_i u_i t^{e_i}`.
    fn solved_part(&self, f: &Zp64, t: Fe, solution: &[Fe]) -> Fe {
        let mut value = f.zero();
        let mut power = f.one();
        let mut degree = 0;
        for (&e, u) in self.unknown.iter().zip(solution) {
            while degree < e {
                power = f.mul(&power, &t);
                degree += 1;
            }
            value = f.add(&value, &f.mul(u, &power));
        }
        value
    }

    fn feed(
        &mut self,
        f: &Zp64,
        xs: &[Fe],
        values: impl Fn(usize) -> Option<Fe>,
        required: usize,
    ) -> Fed {
        if self.result.is_some() {
            return Fed::Done;
        }
        while self.consumed < xs.len() {
            let i = self.consumed;
            self.consumed += 1;
            let Some(y) = values(i) else {
                continue;
            };
            let t = xs[i];
            let residual = f.sub(&y, &self.frozen_part(f, t));
            match &self.solution {
                None => {
                    self.rows.push((t, residual));
                    if self.rows.len() == self.unknown.len() {
                        match solve_powers(f, &self.rows, &self.unknown) {
                            Some(solution) => self.solution = Some(solution),
                            None => return Fed::Refuted,
                        }
                    }
                }
                Some(solution) => {
                    if self.solved_part(f, t, solution) != residual {
                        return Fed::Refuted;
                    }
                    self.checks += 1;
                    if self.checks >= required {
                        let mut solved = solution.iter();
                        let mut poly: Poly = self
                            .known
                            .iter()
                            .map(|c| c.unwrap_or_else(|| *solved.next().expect("a solved value")))
                            .collect();
                        field::trim(f, &mut poly);
                        self.result = Some(poly);
                        return Fed::Done;
                    }
                }
            }
        }
        Fed::Open
    }
}

/// T3: the coefficients `u` of `sum_i u_i x^{e_i}` taking the values `r_j`
/// at the points `x_j` (`rows`, as many as `exponents`), by Gaussian
/// elimination over the prime; `None` when the system is singular.
fn solve_powers(f: &Zp64, rows: &[(Fe, Fe)], exponents: &[usize]) -> Option<Vec<Fe>> {
    let n = exponents.len();
    let width = n + 1;
    let mut m = vec![f.zero(); n * width];
    for (j, (x, r)) in rows.iter().enumerate() {
        let mut power = f.one();
        let mut degree = 0;
        for (i, &e) in exponents.iter().enumerate() {
            while degree < e {
                power = f.mul(&power, x);
                degree += 1;
            }
            m[j * width + i] = power;
        }
        m[j * width + n] = *r;
    }
    for col in 0..n {
        let pivot = (col..n).find(|&row| !f.is_zero(&m[row * width + col]))?;
        if pivot != col {
            for c in col..width {
                m.swap(pivot * width + c, col * width + c);
            }
        }
        let inverse = f.inv(&m[col * width + col]);
        for c in col..width {
            m[col * width + c] = f.mul(&m[col * width + c], &inverse);
        }
        for row in col + 1..n {
            let factor = m[row * width + col];
            if f.is_zero(&factor) {
                continue;
            }
            for c in col..width {
                let value = f.mul(&factor, &m[col * width + c]);
                m[row * width + c] = f.sub(&m[row * width + c], &value);
            }
        }
    }
    let mut solution = vec![f.zero(); n];
    for row in (0..n).rev() {
        let mut value = m[row * width + n];
        for c in row + 1..n {
            value = f.sub(&value, &f.mul(&m[row * width + c], &solution[c]));
        }
        solution[row] = value;
    }
    Some(solution)
}

/// A denominator kept over Q after the first prime (S1): the monic product of
/// `(x - b / a)^m`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct KnownDenominator {
    /// `(b, a, m)` with `a > 0` and `gcd(|b|, a) = 1`.
    roots: Vec<(i64, u64, usize)>,
    /// The numerator degree at the first prime: an interpolation that needs
    /// more than this degree plus one nodes refutes the denominator.
    numerator_degree: usize,
}

impl KnownDenominator {
    /// The degree of the kept denominator.
    fn degree(&self) -> usize {
        self.roots.iter().map(|&(_, _, m)| m).sum()
    }

    fn root(f: &Zp64, b: i64, a: u64) -> Fe {
        let numerator = f.to_element(b.unsigned_abs());
        let numerator = if b < 0 { f.neg(&numerator) } else { numerator };
        f.div(&numerator, &f.to_element(a))
    }

    /// The monic denominator over Q (Option B, B3).
    fn over_q(&self) -> Vec<Rational> {
        let mut poly = vec![Rational::one()];
        for &(b, a, m) in &self.roots {
            let root = &Rational::from(b) / &Rational::from(a as i64);
            for _ in 0..m {
                poly = q_mul(&poly, &[-root.clone(), Rational::one()]);
            }
        }
        poly
    }

    /// The monic denominator modulo `f`.
    fn modulo(&self, f: &Zp64) -> Poly {
        let mut poly = vec![f.one()];
        for &(b, a, m) in &self.roots {
            let r = Self::root(f, b, a);
            for _ in 0..m {
                poly = times_linear(f, &poly, r);
            }
        }
        poly
    }
}

/// `poly * (x - r)`.
fn times_linear(f: &Zp64, poly: &Poly, r: Fe) -> Poly {
    let mut out = vec![f.zero(); poly.len() + 1];
    for (i, c) in poly.iter().enumerate() {
        out[i + 1] = f.add(&out[i + 1], c);
        out[i] = f.sub(&out[i], &f.mul(c, &r));
    }
    out
}

/// The quotient of `poly` by `x - r` (synthetic division, remainder dropped).
fn divide_linear(f: &Zp64, poly: &Poly, r: Fe) -> Poly {
    let n = poly.len().saturating_sub(1);
    let mut quotient = vec![f.zero(); n];
    let mut carry = f.zero();
    for i in (1..=n).rev() {
        carry = f.add(&poly[i], &f.mul(&carry, &r));
        quotient[i - 1] = carry;
    }
    quotient
}

fn small_gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Divide every power of `x - b / a` out of `rest`; the multiplicity.
fn divide_root(f: &Zp64, rest: &mut Poly, b: i64, a: u64) -> usize {
    let r = KnownDenominator::root(f, b, a);
    let mut m = 0;
    while rest.len() > 1 && f.is_zero(&field::horner(f, rest, r)) {
        *rest = divide_linear(f, rest, r);
        m += 1;
    }
    m
}

/// The monic `denominator` (modulo the first prime) as linear factors with
/// rational roots `b / a`, `|b|, a <= KNOWN_ROOT_HEIGHT`; the roots found for
/// earlier outputs (`seen`) are tried first. `None` when a factor of higher
/// degree or a larger root remains.
fn split_small_roots(
    f: &Zp64,
    denominator: &Poly,
    seen: &mut Vec<(i64, u64)>,
) -> Option<Vec<(i64, u64, usize)>> {
    let (roots, rest) = split_with_rest(f, denominator, seen);
    (rest.len() == 1).then_some(roots)
}

/// [`split_small_roots`] with the monic rest it leaves (`[1]`: split).
fn split_with_rest(
    f: &Zp64,
    denominator: &Poly,
    seen: &mut Vec<(i64, u64)>,
) -> (Vec<(i64, u64, usize)>, Poly) {
    let mut rest = denominator.clone();
    let mut roots = vec![];
    for &(b, a) in seen.iter() {
        if rest.len() <= 1 {
            break;
        }
        let m = divide_root(f, &mut rest, b, a);
        if m > 0 {
            roots.push((b, a, m));
        }
    }
    let height = KNOWN_ROOT_HEIGHT as i64;
    'search: for a in 1..=KNOWN_ROOT_HEIGHT {
        for b in -height..=height {
            if rest.len() <= 1 {
                break 'search;
            }
            if small_gcd(b.unsigned_abs(), a) != 1 || seen.contains(&(b, a)) {
                continue;
            }
            let m = divide_root(f, &mut rest, b, a);
            if m > 0 {
                roots.push((b, a, m));
                seen.push((b, a));
            }
        }
    }
    (roots, rest)
}

/// T3c: the monic non-split part `R` of an output's first-prime
/// denominator (degree >= 1), lifted over Q from the images of the primes
/// as its square-free parts `R = prod_j s_j^j` (each `s_j` monic: the
/// product of the distinct factors of multiplicity `j`, of far smaller height
/// than `R` when shared factors repeat; see [`FreezeMode`]).
struct PendingRest {
    /// The small rational roots of the first-prime denominator (as S1's).
    roots: Vec<(i64, u64, usize)>,
    numerator_degree: usize,
    /// Per square-free part `s_j` (multiplicity `j`): the CRT residues of the
    /// non-leading coefficients of `s_j / K_j`; their common modulus.
    parts: Vec<(usize, Vec<Integer>)>,
    modulus: Integer,
    /// Option B (B1): per part, the monic product `K_j` over Q of the small
    /// irreducible factors learned from the first prime (ascending, leading
    /// 1; `[1]`: none learned).
    known: Vec<Vec<Rational>>,
}

/// Option B (B1): a modular factor lifts when every monic coefficient
/// reconstructs from the one prime with `|num| * den` below this bound (as
/// Symbolica 3376c46db's `lift_small_factor`).
const SMALL_FACTOR_BOUND: u64 = 1 << 32;
/// Option B (B1): modular factors are recombined into products of at most
/// this degree (a factor over Q can split modulo the prime), in subsets of
/// 2 to this many factors (sym-5a9c-b4b5, Symbolica 7c2d58a22).
const MAX_RECOMBINED_DEGREE: usize = 8;

/// Option B (B1): the steps of the subset search (partial products counted)
/// per square-free part (Symbolica 7c2d58a22's `RECOMBINATION_BUDGET`).
const RECOMBINATION_BUDGET: usize = 32_768;

/// Option B (B1): whether a monic product with this constant term can lift
/// (Symbolica 7c2d58a22's `promising`): a reconstruction within
/// [`SMALL_FACTOR_BOUND`] needs a large Euclidean quotient. A screen only:
/// the product is then lifted (and later checked) as any learned factor.
fn promising(f: &Zp64, constant: &Fe) -> bool {
    let mut a = f.get_prime();
    let mut b = field::to_u64(f, constant);
    let threshold = (a / SMALL_FACTOR_BOUND).saturating_sub(2);
    while b != 0 {
        if a / b >= threshold {
            return true;
        }
        (a, b) = (b, a % b);
    }
    false
}

/// Option B (B1): extend `selected` (indices into `pending`, decreasing) by
/// `left` more factors of total degree at most `degree_left` whose product
/// with them lifts ([`lift_small_factor`]); every candidate counts against
/// `budget` (Symbolica 7c2d58a22's `match_product`).
fn match_product(
    f: &Zp64,
    pending: &[Poly],
    selected: &mut Vec<usize>,
    left: usize,
    degree_left: usize,
    constant: Fe,
    budget: &mut usize,
) -> Option<Vec<Rational>> {
    let last = *selected.last().expect("a selected factor");
    for i in left - 1..last {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let degree = pending[i].len() - 1;
        if degree + (left - 1) > degree_left {
            continue;
        }
        let c = f.mul(&constant, &pending[i][0]);
        selected.push(i);
        if left > 1 {
            if let Some(product) = match_product(f, pending, selected, left - 1, degree_left - degree, c, budget) {
                return Some(product);
            }
        } else if promising(f, &c) {
            let product = selected
                .iter()
                .fold(vec![f.one()], |acc, &j| poly_mul(f, &acc, &pending[j]));
            if let Some(lifted) = lift_small_factor(f, &product) {
                return Some(lifted);
            }
        }
        selected.pop();
    }
    None
}

/// Option B (B1): the monic rational polynomial (ascending, leading 1) whose
/// reduction is the monic modular `factor`, if every coefficient is small.
fn lift_small_factor(f: &Zp64, factor: &Poly) -> Option<Vec<Rational>> {
    let modulus = Integer::from(f.get_prime());
    let bound = Integer::from(SMALL_FACTOR_BOUND);
    let mut out = Vec::with_capacity(factor.len());
    for c in &factor[..factor.len() - 1] {
        let q = Rational::maximal_quotient_reconstruction(
            &Integer::from(field::to_u64(f, c)),
            &modulus,
            None,
        )
        .ok()?;
        if q.numerator_ref().abs() * q.denominator_ref() >= bound {
            return None;
        }
        out.push(q);
    }
    out.push(Rational::one());
    Some(out)
}

/// `a * b` over Q (dense ascending).
fn q_mul(a: &[Rational], b: &[Rational]) -> Vec<Rational> {
    let mut out = vec![Rational::zero(); a.len() + b.len() - 1];
    for (i, x) in a.iter().enumerate() {
        for (j, y) in b.iter().enumerate() {
            out[i + j] = &out[i + j] + &(x * y);
        }
    }
    out
}

/// Option B (B1): split the monic square-free `part` (modulo the first
/// prime) into `K` (monic over Q: the product of its small irreducible
/// factors, lifted from this prime alone, single or recombined in subsets of
/// up to [`MAX_RECOMBINED_DEGREE`] factors and degree) and the monic quotient `part /
/// K` modulo the prime (the factors that did not lift).
fn small_factors(f: &Zp64, part: &Poly) -> (Vec<Rational>, Poly) {
    use symbolica::poly::PolyVariable;
    use symbolica::poly::factor::Factorize;
    use symbolica::poly::polynomial::MultivariatePolynomial;
    let variables = Arc::new(vec![PolyVariable::Temporary(0)]);
    let mut p: MultivariatePolynomial<Zp64, u16> =
        MultivariatePolynomial::new(f, Some(part.len()), variables);
    for (i, c) in part.iter().enumerate() {
        if !f.is_zero(c) {
            p.append_monomial(*c, &[i as u16]);
        }
    }
    let dense = |q: &MultivariatePolynomial<Zp64, u16>| -> Poly {
        let mut out = vec![f.zero(); q.degree(0) as usize + 1];
        for t in q.into_iter() {
            out[t.exponents[0] as usize] = *t.coefficient;
        }
        field::make_monic(f, &mut out);
        out
    };
    let mut pending: Vec<Poly> = vec![];
    let mut known = vec![Rational::one()];
    for (factor, _) in p.factor() {
        if factor.is_constant() {
            continue;
        }
        let factor = dense(&factor);
        match lift_small_factor(f, &factor) {
            Some(lifted) => known = q_mul(&known, &lifted),
            None => pending.push(factor),
        }
    }
    // Recombine subsets of 2 up to MAX_RECOMBINED_DEGREE of the modular
    // factors left (pairs first), within the budget: a match removes its
    // factors (Symbolica 7c2d58a22's `recombine`).
    let mut budget = RECOMBINATION_BUDGET;
    let mut selected = Vec::with_capacity(MAX_RECOMBINED_DEGREE);
    for size in 2..=MAX_RECOMBINED_DEGREE {
        let mut remaining = pending.len();
        while remaining >= size && budget > 0 {
            remaining -= 1;
            let degree = pending[remaining].len() - 1;
            if degree + size - 1 > MAX_RECOMBINED_DEGREE {
                continue;
            }
            selected.clear();
            selected.push(remaining);
            let constant = pending[remaining][0];
            if let Some(lifted) = match_product(
                f,
                &pending,
                &mut selected,
                size - 1,
                MAX_RECOMBINED_DEGREE - degree,
                constant,
                &mut budget,
            ) {
                known = q_mul(&known, &lifted);
                // `selected` is decreasing: each removal keeps the next index.
                for &i in &selected {
                    pending.remove(i);
                }
                remaining -= size - 1;
            }
        }
    }
    let quotient = pending
        .iter()
        .fold(vec![f.one()], |acc, factor| poly_mul(f, &acc, factor));
    (known, quotient)
}

/// A polynomial over Q modulo the prime of `f` (`None` when the prime
/// divides a coefficient's denominator).
fn reduce_rational_poly(f: &Zp64, poly: &[Rational]) -> Option<Poly> {
    poly.iter()
        .map(|c| {
            let den = field::reduce(f, c.denominator_ref());
            (!f.is_zero(&den)).then(|| f.div(&field::reduce(f, c.numerator_ref()), &den))
        })
        .collect()
}

/// Why [`PendingRest::rest_of`] did not absorb an image.
#[derive(Debug, PartialEq, Eq)]
enum RestRefusal {
    /// The image's degrees, a small root or the multiplicity pattern differ
    /// from the first prime's (an unlucky prime or another denominator).
    Pattern,
    /// Option B (B1): a learned factor `K_j` does not divide its part
    /// modulo this prime (or the prime divides one of its denominators).
    Factor,
}

impl PendingRest {
    #[cfg(test)]
    fn new(f: &Zp64, roots: Vec<(i64, u64, usize)>, numerator_degree: usize, rest: &Poly) -> Self {
        Self::new_factored(f, roots, numerator_degree, rest, FactorRestMode::Off)
    }

    /// With `factor` on (Option B, B1): learn each part's small irreducible
    /// factors at this first prime and lift only the quotient across the
    /// primes (`mutate`: every nontrivial learned product made wrong).
    fn new_factored(
        f: &Zp64,
        roots: Vec<(i64, u64, usize)>,
        numerator_degree: usize,
        rest: &Poly,
        factor: FactorRestMode,
    ) -> Self {
        let mut known = vec![];
        let parts = square_free(f, rest)
            .into_iter()
            .map(|(j, part)| {
                let (mut k, quotient) = if factor.on() {
                    small_factors(f, &part)
                } else {
                    (vec![Rational::one()], part)
                };
                if factor.mutates(1) && k.len() > 1 {
                    // K + 1 is coprime to K (and still monic).
                    k[0] = &k[0] + &Rational::one();
                }
                known.push(k);
                let lower = quotient[..quotient.len() - 1]
                    .iter()
                    .map(|c| Integer::from(field::to_u64(f, c)))
                    .collect();
                (j, lower)
            })
            .collect();
        Self {
            roots,
            numerator_degree,
            parts,
            modulus: Integer::from(f.get_prime()),
            known,
        }
    }

    /// Option B (B1): whether any part has learned factors, and whether every
    /// part is known from the first prime alone.
    fn learned(&self) -> (bool, bool) {
        let any = self.known.iter().any(|k| k.len() > 1);
        let all = self.parts.iter().all(|(_, lower)| lower.is_empty());
        (any, all)
    }

    fn roots_degree(&self) -> usize {
        self.roots.iter().map(|&(_, _, m)| m).sum()
    }

    fn rest_degree(&self) -> usize {
        self.parts
            .iter()
            .zip(&self.known)
            .map(|((j, lower), k)| j * (lower.len() + k.len() - 1))
            .sum()
    }

    /// Option B (B2): the degree of the part still lifting, `R' = prod_j (s_j
    /// / K_j)^j`.
    fn unknown_degree(&self) -> usize {
        self.parts.iter().map(|(j, lower)| j * lower.len()).sum()
    }

    /// Option B (B3): the known part `K = roots x prod_j K_j^j` over Q
    /// (monic).
    fn known_over_q(&self) -> Vec<Rational> {
        let mut product = KnownDenominator {
            roots: self.roots.clone(),
            numerator_degree: self.numerator_degree,
        }
        .over_q();
        for ((j, _), known) in self.parts.iter().zip(&self.known) {
            if known.len() > 1 {
                for _ in 0..*j {
                    product = q_mul(&product, known);
                }
            }
        }
        product
    }

    /// Option B (B2): the known part `K = roots x prod_j K_j^j` modulo `f`
    /// (monic; `None` when the prime divides a learned coefficient's
    /// denominator).
    fn known_modulo(&self, f: &Zp64) -> Option<Poly> {
        let mut product = KnownDenominator {
            roots: self.roots.clone(),
            numerator_degree: self.numerator_degree,
        }
        .modulo(f);
        for ((j, _), known) in self.parts.iter().zip(&self.known) {
            if known.len() > 1 {
                let k = reduce_rational_poly(f, known)?;
                for _ in 0..*j {
                    product = poly_mul(f, &product, &k);
                }
            }
        }
        Some(product)
    }

    /// The square-free parts of `R` modulo the prime of an image `numerator /
    /// denominator` (monic), each divided by its learned factors `K_j`
    /// (B1), non-leading coefficients; refused when the image's degrees, a
    /// small root or the multiplicity pattern differ from the first prime's,
    /// or (B1) when a learned `K_j` does not divide its part.
    fn rest_of(
        &self,
        f: &Zp64,
        numerator: &Poly,
        denominator: &Poly,
    ) -> Result<Vec<Vec<u64>>, RestRefusal> {
        if numerator.len() != self.numerator_degree + 1
            || denominator.len() != self.roots_degree() + self.rest_degree() + 1
        {
            return Err(RestRefusal::Pattern);
        }
        let mut rest = denominator.clone();
        for &(b, a, m) in &self.roots {
            let r = KnownDenominator::root(f, b, a);
            for _ in 0..m {
                if !f.is_zero(&field::horner(f, &rest, r)) {
                    return Err(RestRefusal::Pattern);
                }
                rest = divide_linear(f, &rest, r);
            }
        }
        if rest.last() != Some(&f.one()) {
            return Err(RestRefusal::Pattern);
        }
        let parts = square_free(f, &rest);
        let same = parts.len() == self.parts.len()
            && parts.iter().zip(self.parts.iter().zip(&self.known)).all(
                |((j, part), ((k, lower), known))| {
                    j == k && part.len() == lower.len() + known.len()
                },
            );
        if !same {
            return Err(RestRefusal::Pattern);
        }
        // B1: divide each part by its learned K_j modulo this prime; a
        // remainder (or a prime dividing K_j) refuses the image, so a wrong
        // factor stops this output's lift (fail closed: no denominator kept).
        parts
            .iter()
            .zip(&self.known)
            .map(|((_, part), known)| {
                let quotient = if known.len() > 1 {
                    let k = reduce_rational_poly(f, known).ok_or(RestRefusal::Factor)?;
                    let (q, r) = field::quot_rem(f, part, &k);
                    if !r.is_empty() {
                        return Err(RestRefusal::Factor);
                    }
                    q
                } else {
                    part.clone()
                };
                Ok(quotient[..quotient.len() - 1]
                    .iter()
                    .map(|c| field::to_u64(f, c))
                    .collect())
            })
            .collect()
    }

    /// Absorb the parts modulo `prime`; their rationals once every
    /// coefficient reconstructs within the margin.
    fn absorb(&mut self, prime: u64, parts: &[Vec<u64>]) -> Option<Vec<(usize, Vec<Rational>)>> {
        let p = Integer::from(prime);
        for ((_, residues), values) in self.parts.iter_mut().zip(parts) {
            for (residue, &value) in residues.iter_mut().zip(values) {
                *residue = Integer::chinese_remainder(
                    Integer::from(value),
                    std::mem::replace(residue, Integer::zero()),
                    p.clone(),
                    self.modulus.clone(),
                );
            }
        }
        self.modulus = &self.modulus * &p;
        self.reconstruct()
    }

    fn reconstruct(&self) -> Option<Vec<(usize, Vec<Rational>)>> {
        let bound = super::lift::margin_bound(&self.modulus, super::lift::GUESS_MARGIN_BITS);
        self.parts
            .iter()
            .zip(&self.known)
            .map(|((j, residues), known)| {
                let mut rationals = residues
                    .iter()
                    .map(|residue| {
                        let q = Rational::maximal_quotient_reconstruction(residue, &self.modulus, None)
                            .ok()?;
                        super::lift::within_margin(&q, &bound).then_some(q)
                    })
                    .collect::<Option<Vec<Rational>>>()?;
                if known.len() > 1 {
                    // B1: s_j = K_j * (s_j / K_j), both monic.
                    rationals.push(Rational::one());
                    rationals = q_mul(known, &rationals);
                    rationals.pop();
                }
                Some((*j, rationals))
            })
            .collect()
    }
}

/// `p'` over the prime.
fn derivative(f: &Zp64, p: &Poly) -> Poly {
    let mut out: Poly = p
        .iter()
        .enumerate()
        .skip(1)
        .map(|(i, c)| f.mul(c, &f.to_element(i as u64)))
        .collect();
    field::trim(f, &mut out);
    out
}

/// `a - b` over the prime.
fn poly_sub(f: &Zp64, a: &Poly, b: &Poly) -> Poly {
    let mut out = vec![f.zero(); a.len().max(b.len())];
    for (i, c) in a.iter().enumerate() {
        out[i] = *c;
    }
    for (i, c) in b.iter().enumerate() {
        out[i] = f.sub(&out[i], c);
    }
    field::trim(f, &mut out);
    out
}

/// T3c: the square-free decomposition (Yun) of a monic `r` over a prime
/// above its degree: `[(j, s_j)]` with `s_j` monic of degree >= 1 and
/// `r = prod_j s_j^j`.
fn square_free(f: &Zp64, r: &Poly) -> Vec<(usize, Poly)> {
    let d = derivative(f, r);
    let a = field::gcd(f, r, &d);
    let (mut b, _) = field::quot_rem(f, r, &a);
    let (c, _) = field::quot_rem(f, &d, &a);
    let mut e = poly_sub(f, &c, &derivative(f, &b));
    let mut parts = vec![];
    let mut j = 1;
    while b.len() > 1 {
        let a = field::gcd(f, &b, &e);
        let (next_b, _) = field::quot_rem(f, &b, &a);
        let (next_c, _) = field::quot_rem(f, &e, &a);
        if a.len() > 1 {
            parts.push((j, a));
        }
        e = poly_sub(f, &next_c, &derivative(f, &next_b));
        b = next_b;
        j += 1;
    }
    parts
}

/// `a * b` over the prime.
fn poly_mul(f: &Zp64, a: &Poly, b: &Poly) -> Poly {
    let mut out = vec![f.zero(); a.len() + b.len() - 1];
    for (i, x) in a.iter().enumerate() {
        for (j, y) in b.iter().enumerate() {
            out[i + j] = f.add(&out[i + j], &f.mul(x, y));
        }
    }
    out
}

/// T3: an interpolation started as a frozen solve (refuted when it ends in
/// any other state: a frozen numerator value was wrong).
const FROM_SOLVE: u8 = 1;
/// T3b/T3c: an interpolation started as S1's Newton on a frozen or lifted
/// denominator (refuted when it ends in Thiele: the denominator was wrong).
const FROM_DENOMINATOR: u8 = 2;
/// B5: an interpolation started as a shifted solve (refuted when it ends in
/// any other state: the Taylor form was wrong).
const FROM_TAYLOR: u8 = 3;

/// Outcome of feeding samples to a [`Newton`] interpolation.
enum Fed {
    Done,
    Open,
    /// A point disagreed while the nodes were at their limit.
    Refuted,
}

/// opcount1 S1: incremental Newton interpolation of a polynomial over one
/// prime field, with Thiele's stopping rule.
struct Newton {
    nodes: Vec<Fe>,
    /// Divided differences: the interpolant is `sum_k c_k prod_{j<k} (x - x_j)`.
    coefficients: Vec<Fe>,
    checks: usize,
    consumed: usize,
    result: Option<Poly>,
}

impl Newton {
    fn new() -> Self {
        Self {
            nodes: vec![],
            coefficients: vec![],
            checks: 0,
            consumed: 0,
            result: None,
        }
    }

    /// The interpolant at `t` and `prod_j (t - x_j)`.
    fn eval(&self, f: &Zp64, t: Fe) -> (Fe, Fe) {
        let mut value = f.zero();
        for (c, x) in self.coefficients.iter().zip(&self.nodes).rev() {
            value = f.add(&f.mul(&value, &f.sub(&t, x)), c);
        }
        let mut weight = f.one();
        for x in &self.nodes {
            weight = f.mul(&weight, &f.sub(&t, x));
        }
        (value, weight)
    }

    /// Consume the samples `xs[i]` with values `values(i)` (`None`: skip the
    /// point) until `required` consecutive fresh samples agree with the
    /// interpolant of at most `limit` nodes.
    fn feed(
        &mut self,
        f: &Zp64,
        xs: &[Fe],
        values: impl Fn(usize) -> Option<Fe>,
        required: usize,
        limit: usize,
    ) -> Fed {
        if self.result.is_some() {
            return Fed::Done;
        }
        while self.consumed < xs.len() {
            let i = self.consumed;
            self.consumed += 1;
            let Some(y) = values(i) else {
                continue;
            };
            let t = xs[i];
            let (value, weight) = self.eval(f, t);
            if !self.nodes.is_empty() && value == y {
                self.checks += 1;
                if self.checks >= required {
                    self.result = Some(self.monomial(f));
                    return Fed::Done;
                }
                continue;
            }
            self.checks = 0;
            if self.nodes.len() >= limit || f.is_zero(&weight) {
                return Fed::Refuted;
            }
            self.coefficients.push(f.div(&f.sub(&y, &value), &weight));
            self.nodes.push(t);
        }
        Fed::Open
    }

    /// The interpolant in ascending monomial coefficients, trimmed.
    fn monomial(&self, f: &Zp64) -> Poly {
        let mut poly: Poly = vec![];
        for (c, x) in self.coefficients.iter().zip(&self.nodes).rev() {
            poly = if poly.is_empty() {
                vec![*c]
            } else {
                let mut next = times_linear(f, &poly, *x);
                next[0] = f.add(&next[0], c);
                next
            };
        }
        field::trim(f, &mut poly);
        poly
    }
}

/// B5: a Taylor form of the lift modulo one prime (see [`ShiftedSolve`]).
struct ShiftedForm {
    power: usize,
    /// The steps `(c_k, a_k)` modulo the prime (`a_k` zero in the unknown
    /// interval).
    steps: Vec<(Fe, Fe)>,
    low: usize,
}

impl ShiftedForm {
    /// `None` when the prime divides a known coefficient's denominator.
    fn new(f: &Zp64, taylor: &Taylor) -> Option<Self> {
        let steps = taylor
            .steps
            .iter()
            .map(|(c, r)| {
                let d = field::reduce(f, r.denominator_ref());
                (!f.is_zero(&d)).then(|| {
                    (field::reduce(f, &Integer::from(*c)), f.div(&field::reduce(f, r.numerator_ref()), &d))
                })
            })
            .collect::<Option<Vec<(Fe, Fe)>>>()?;
        Some(Self {
            power: taylor.power,
            steps,
            low: taylor.low,
        })
    }

    /// `(offset(x), factor(x))`.
    fn at(&self, f: &Zp64, x: Fe) -> (Fe, Fe) {
        let monomial = power_of(f, x, self.power);
        let mut offset = f.zero();
        for (c, a) in self.steps.iter().rev() {
            offset = f.add(a, &f.mul(&f.sub(&x, c), &offset));
        }
        let mut factor = monomial;
        for (c, _) in &self.steps[..self.low] {
            factor = f.mul(&factor, &f.sub(&x, c));
        }
        (f.mul(&monomial, &offset), factor)
    }

    /// `offset + factor U` in ascending monomial coefficients, trimmed.
    fn numerator(&self, f: &Zp64, u: &Poly) -> Poly {
        // a_0 + (x - c_0) (a_1 + ...), from the last step (nested in place).
        let mut inner: Poly = vec![];
        for (c, a) in self.steps.iter().rev() {
            let mut carry = *a;
            for v in inner.iter_mut() {
                let next = f.sub(&carry, &f.mul(c, &*v));
                carry = *v;
                *v = next;
            }
            inner.push(carry);
        }
        if !u.is_empty() {
            let mut factor: Poly = vec![f.one()];
            for (c, _) in &self.steps[..self.low] {
                factor = times_linear(f, &factor, *c);
            }
            let product = poly_mul(f, &factor, u);
            if inner.len() < product.len() {
                inner.resize(product.len(), f.zero());
            }
            for (c, p) in inner.iter_mut().zip(&product) {
                *c = f.add(&*c, p);
            }
        }
        let mut poly = vec![f.zero(); self.power];
        poly.extend(inner);
        field::trim(f, &mut poly);
        poly
    }
}

/// `x^e` over the prime.
fn power_of(f: &Zp64, x: Fe, e: usize) -> Fe {
    let mut value = f.one();
    for _ in 0..e {
        value = f.mul(&value, &x);
    }
    value
}

/// B5: the numerator of an output with a kept denominator from a Taylor form
/// of the lift (`numerator.rs`): `N(x) = offset(x) + factor(x) U(x)` with
/// `offset = x^power (a_0 + (x - c_0) (a_1 + ...))` (the unknown steps zero),
/// `factor = x^power prod_{k < low} (x - c_k)` and `U` of degree below the
/// unknowns, interpolated by S1's
/// Newton (at most `unknowns` nodes) from `(value x D - offset) / factor` at
/// the prime's points and checked at `verification_points` further ones (no
/// unknown: the offset alone, checked). Any disagreement refutes the form:
/// S1's Newton on all the prime's points, and no Taylor form for the output
/// again (see [`FactorRestMode`]).
struct ShiftedSolve {
    form: ShiftedForm,
    unknowns: usize,
    newton: Newton,
    checks: usize,
    consumed: usize,
    result: Option<Poly>,
}

impl ShiftedSolve {
    /// `None` when the prime divides a known coefficient's denominator.
    fn new(f: &Zp64, taylor: &Taylor) -> Option<Self> {
        Some(Self {
            form: ShiftedForm::new(f, taylor)?,
            unknowns: taylor.unknowns(),
            newton: Newton::new(),
            checks: 0,
            consumed: 0,
            result: None,
        })
    }

    /// The points of the solve so far (Newton's nodes).
    fn nodes(&self) -> usize {
        self.newton.nodes.len()
    }

    fn feed(
        &mut self,
        f: &Zp64,
        xs: &[Fe],
        values: impl Fn(usize) -> Option<Fe>,
        required: usize,
    ) -> Fed {
        if self.result.is_some() {
            return Fed::Done;
        }
        if self.unknowns == 0 {
            while self.consumed < xs.len() {
                let i = self.consumed;
                self.consumed += 1;
                let Some(y) = values(i) else {
                    continue;
                };
                if y != self.form.at(f, xs[i]).0 {
                    return Fed::Refuted;
                }
                self.checks += 1;
                if self.checks >= required {
                    self.result = Some(self.form.numerator(f, &vec![]));
                    return Fed::Done;
                }
            }
            return Fed::Open;
        }
        let form = &self.form;
        let reduced = |i: usize| {
            let y = values(i)?;
            let (offset, factor) = form.at(f, xs[i]);
            (!f.is_zero(&factor)).then(|| f.div(&f.sub(&y, &offset), &factor))
        };
        let fed = self.newton.feed(f, xs, reduced, required, self.unknowns);
        if let Fed::Done = fed {
            let u = self.newton.result.clone().unwrap_or_default();
            self.result = Some(self.form.numerator(f, &u));
        }
        fed
    }
}

/// Option B (B2): rational interpolation over one prime with prescribed
/// degree bounds `(n, m)`: Symbolica's [`NewtonInterpolator`] on the first `n
/// + m + 1` samples, then its Cauchy reconstruction (the extended Euclidean
/// algorithm on the interpolant and `prod (x - x_i)`: the unique reduced
/// `numerator / denominator`, monic denominator, with `deg numerator <= n`,
/// `deg denominator <= m` and the samples' values), checked at the next
/// `required` fresh samples (Thiele's stopping rule). No such pair (none
/// within the bounds, or a denominator vanishing at a sample) or a
/// disagreeing check refutes.
struct Cauchy {
    n: usize,
    m: usize,
    newton: NewtonInterpolator<Zp64>,
    candidate: Option<(Poly, Poly)>,
    checks: usize,
    consumed: usize,
    result: Option<(Poly, Poly)>,
}

impl Cauchy {
    fn new(f: &Zp64, n: usize, m: usize) -> Self {
        Self {
            n,
            m,
            newton: NewtonInterpolator::with_capacity(f, n + m + 1),
            candidate: None,
            checks: 0,
            consumed: 0,
            result: None,
        }
    }

    /// The samples of the reconstruction so far.
    fn points(&self) -> usize {
        self.newton.len()
    }

    /// Consume the samples `xs[i]` with values `values(i)`.
    fn feed(&mut self, f: &Zp64, xs: &[Fe], values: impl Fn(usize) -> Fe, required: usize) -> Fed {
        if self.result.is_some() {
            return Fed::Done;
        }
        // At least one agreement, as Thiele.
        let required = required.max(1);
        while self.consumed < xs.len() {
            let i = self.consumed;
            self.consumed += 1;
            let (x, value) = (xs[i], values(i));
            let Some((numerator, denominator)) = &self.candidate else {
                // A repeated point cannot occur (the points of a prime are
                // distinct); refuted all the same.
                if self.newton.push(x, value).is_none() {
                    return Fed::Refuted;
                }
                if self.newton.len() == self.n + self.m + 1 {
                    let Some(found) = UnivariatePolynomial::rational_reconstruct_mod_coefficients(
                        f,
                        self.newton.coefficients(),
                        self.newton.master_polynomial(),
                        self.n,
                        self.m,
                    ) else {
                        return Fed::Refuted;
                    };
                    self.candidate = Some((found.numerator, found.denominator));
                }
                continue;
            };
            if f.mul(&value, &field::horner(f, denominator, x)) != field::horner(f, numerator, x) {
                return Fed::Refuted;
            }
            self.checks += 1;
            if self.checks >= required {
                self.result = self.candidate.take();
                return Fed::Done;
            }
        }
        Fed::Open
    }
}

/// The interpolation of one output at one prime.
enum Interpolation {
    Thiele(Thiele),
    /// S1: the numerator `value x denominator` by Newton, the kept denominator
    /// modulo this prime, and the most nodes allowed.
    Known {
        newton: Newton,
        denominator: Poly,
        limit: usize,
    },
    /// A kept denominator refuted at this prime: Thiele on all its points.
    FellBack(Thiele),
    /// T3: S1 with frozen numerator coefficients (the kept denominator modulo
    /// this prime and S1's node limit, for the fallback).
    Frozen {
        solve: FrozenSolve,
        denominator: Poly,
        limit: usize,
    },
    /// Option B (B2): `value x known` (the known part of the denominator
    /// modulo this prime) with prescribed degree bounds, on `limit` points
    /// plus the checks.
    Partial {
        solve: Cauchy,
        known: Poly,
        limit: usize,
    },
    /// B5: S1 with a Taylor form of the numerator (the kept denominator
    /// modulo this prime and S1's node limit, for the fallback).
    Shifted {
        solve: ShiftedSolve,
        denominator: Poly,
        limit: usize,
    },
}

/// What [`Interpolation::feed`] does after a refutation.
enum Refutation {
    /// A kept denominator: Thiele on all the points.
    Known,
    /// Frozen values or a Taylor form: S1's Newton on all the points.
    Frozen(Poly, usize),
}

impl Interpolation {
    fn feed(&mut self, f: &Zp64, xs: &[Fe], ys: &[Fe], required: usize) -> bool {
        let refutation = match self {
            Self::Thiele(state) | Self::FellBack(state) => {
                return state.feed(f, xs, ys, required);
            }
            Self::Partial { solve, known, .. } => {
                let known = &*known;
                let values = |i: usize| f.mul(&ys[i], &field::horner(f, known, xs[i]));
                match solve.feed(f, xs, values, required) {
                    Fed::Done => return true,
                    Fed::Open => return false,
                    Fed::Refuted => Refutation::Known,
                }
            }
            Self::Known {
                newton,
                denominator,
                limit,
            } => {
                let denominator = &*denominator;
                let values = |i: usize| {
                    let d = field::horner(f, denominator, xs[i]);
                    (!f.is_zero(&d)).then(|| f.mul(&ys[i], &d))
                };
                match newton.feed(f, xs, values, required, *limit) {
                    Fed::Done => return true,
                    Fed::Open => return false,
                    Fed::Refuted => Refutation::Known,
                }
            }
            Self::Frozen {
                solve,
                denominator,
                limit,
            } => {
                let kept = &*denominator;
                let values = |i: usize| {
                    let d = field::horner(f, kept, xs[i]);
                    (!f.is_zero(&d)).then(|| f.mul(&ys[i], &d))
                };
                match solve.feed(f, xs, values, required) {
                    Fed::Done => return true,
                    Fed::Open => return false,
                    Fed::Refuted => Refutation::Frozen(std::mem::take(denominator), *limit),
                }
            }
            Self::Shifted {
                solve,
                denominator,
                limit,
            } => {
                let kept = &*denominator;
                let values = |i: usize| {
                    let d = field::horner(f, kept, xs[i]);
                    (!f.is_zero(&d)).then(|| f.mul(&ys[i], &d))
                };
                match solve.feed(f, xs, values, required) {
                    Fed::Done => return true,
                    Fed::Open => return false,
                    Fed::Refuted => Refutation::Frozen(std::mem::take(denominator), *limit),
                }
            }
        };
        match refutation {
            Refutation::Known => {
                let mut state = Thiele::new(f);
                let done = state.feed(f, xs, ys, required);
                *self = Self::FellBack(state);
                done
            }
            Refutation::Frozen(denominator, limit) => {
                *self = Self::Known {
                    newton: Newton::new(),
                    denominator,
                    limit,
                };
                self.feed(f, xs, ys, required)
            }
        }
    }

    fn nodes(&self) -> usize {
        match self {
            Self::Thiele(state) | Self::FellBack(state) => state.nodes,
            Self::Partial { solve, .. } => solve.points(),
            Self::Known { newton, .. } => newton.nodes.len(),
            Self::Frozen { solve, .. } => solve.rows.len(),
            Self::Shifted { solve, .. } => solve.nodes(),
        }
    }

    /// The converged image as coprime numerator and monic denominator.
    fn result(&self, f: &Zp64) -> Option<(Poly, Poly)> {
        match self {
            Self::Thiele(state) | Self::FellBack(state) => state.result.clone(),
            Self::Partial { solve, known, .. } => {
                solve.result.as_ref().map(|(numerator, denominator)| {
                    reduced_known(f, numerator, &poly_mul(f, denominator, known))
                })
            }
            Self::Known {
                newton,
                denominator,
                ..
            } => newton
                .result
                .as_ref()
                .map(|numerator| reduced_known(f, numerator, denominator)),
            Self::Frozen {
                solve, denominator, ..
            } => solve
                .result
                .as_ref()
                .map(|numerator| reduced_known(f, numerator, denominator)),
            Self::Shifted {
                solve, denominator, ..
            } => solve
                .result
                .as_ref()
                .map(|numerator| reduced_known(f, numerator, denominator)),
        }
    }
}

/// `numerator / denominator` reduced as a Thiele result: coprime, monic
/// denominator.
fn reduced_known(f: &Zp64, numerator: &Poly, denominator: &Poly) -> (Poly, Poly) {
    if numerator.is_empty() {
        return (vec![], vec![f.one()]);
    }
    let g = field::gcd(f, numerator, denominator);
    let (mut numerator, _) = field::quot_rem(f, numerator, &g);
    let (mut denominator, _) = field::quot_rem(f, denominator, &g);
    let lead = f.inv(denominator.last().expect("nonzero kept denominator"));
    for c in numerator.iter_mut().chain(denominator.iter_mut()) {
        *c = f.mul(&*c, &lead);
    }
    field::trim(f, &mut numerator);
    (numerator, denominator)
}

/// Values of all output terminals (or composed outputs) at the good points
/// of one prime.
struct PrimeSamples<'p> {
    field: Zp64,
    xs: Vec<Fe>,
    ys: Vec<Vec<Fe>>,
    used: HashSet<u64>,
    rng: StdRng,
    /// Points drawn, including bad ones.
    drawn: usize,
    /// The terminal composition modulo this prime, when composing.
    program: Option<Arc<PrimeProgram<'p>>>,
    /// The prime reduces a composition coefficient's denominator to zero.
    unusable: bool,
}

impl<'p> PrimeSamples<'p> {
    fn new(prime: u64, seed: u64, terminals: usize, compose: Option<&'p Program>) -> Self {
        let field = Zp64::new(prime);
        let (program, unusable) = match compose.map(|program| program.reduce(&field)) {
            None => (None, false),
            Some(Some(program)) => (Some(Arc::new(program)), false),
            Some(None) => (None, true),
        };
        Self {
            field,
            xs: vec![],
            ys: vec![vec![]; terminals],
            used: HashSet::new(),
            rng: StdRng::seed_from_u64(seed ^ prime.rotate_left(17)),
            drawn: 0,
            program,
            unusable,
        }
    }

    fn fresh_points(&mut self, count: usize) -> Vec<Fe> {
        let p = self.field.get_prime();
        let mut points = Vec::with_capacity(count);
        while points.len() < count {
            let value = self.rng.random_range(2..p);
            if self.used.insert(value) {
                points.push(self.field.to_element(value));
            }
        }
        self.drawn += count;
        points
    }

    fn absorb(
        &mut self,
        points: &[Fe],
        batch: &ReplayBatch,
        slots: &[usize],
        statistics: &mut ModularStatistics,
    ) {
        let width = points.len();
        export_batch(&self.field, points, batch, slots);
        for (j, x) in points.iter().enumerate() {
            if !batch.good[j] {
                statistics.bad_points += 1;
                continue;
            }
            self.xs.push(*x);
            for (ys, &slot) in self.ys.iter_mut().zip(slots) {
                ys.push(batch.values[slot * width + j]);
            }
        }
    }
}

/// Astra A/B (A): `RUSTRED_SAMPLED_EXPORT=<file>` appends one JSON line per
/// replay batch: prime, points, finite mask, the cancellation checks of the
/// batch and, per output terminal, its values at the points (u64 residues).
fn export_batch(field: &Zp64, points: &[Fe], batch: &ReplayBatch, slots: &[usize]) {
    let Some(path) = std::env::var_os("RUSTRED_SAMPLED_EXPORT") else {
        return;
    };
    let width = points.len();
    let to = |x: &Fe| super::field::to_u64(field, x);
    let line = serde_json::json!({
        "prime": field.get_prime(),
        "points": points.iter().map(to).collect::<Vec<_>>(),
        "finite": batch.good,
        "cancel_checks": batch.cancel_checks,
        "values": slots
            .iter()
            .map(|&slot| (0..width).map(|j| to(&batch.values[slot * width + j])).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
    });
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

/// The first `count` reconstruction points drawn at `prime` (test hook).
#[cfg(test)]
pub(super) fn first_points(seed: u64, prime: u64, count: usize) -> Vec<u64> {
    let mut samples = PrimeSamples::new(prime, seed, 0, None);
    let field = samples.field.clone();
    samples
        .fresh_points(count)
        .iter()
        .map(|x| super::field::to_u64(&field, x))
        .collect()
}

/// One replay batch: points of the prime `owner` of the round.
struct Job<'p> {
    owner: usize,
    field: Zp64,
    points: Vec<Fe>,
    /// The terminal composition modulo the job's prime, when composing.
    program: Option<Arc<PrimeProgram<'p>>>,
}

/// memlow3: the narrowest batch the scheduler cuts (unless `batch_points`
/// or a points bound is smaller). It was an eighth of `batch_points` (16):
/// narrower batches let more threads share a round's points (the discovery
/// growth rounds of 16-31 points ran as one batch on one thread) and a
/// bound on the points in flight. Measured on a 7.1e8-op trace (EPYC 7742,
/// scalar kernel, 1 to 32 batches at once), the cost per op and point of a
/// whole-trace batch is 7.6-9.3 ns at 16-64 points, 9.7-10.5 at 8, 10.8-13.9
/// at 4 and 13.7-16.6 at 2: 4 points cost about an eighth more than 8 for
/// twice the threads under the same points; 2 points cost half as much
/// again. Where the AVX-512 kernels run, a batch narrower than their 8-point
/// packet takes the scalar path, so the narrowest batch is the packet there
/// (`simd::packet_points`). `RUSTRED_SAMPLED_MIN_WIDTH=<points>`
/// overrides both (measurement).
const MIN_BATCH_POINTS: usize = 4;

/// The narrowest batch on this machine (see [`MIN_BATCH_POINTS`]).
fn min_width_floor() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("RUSTRED_SAMPLED_MIN_WIDTH")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&n: &usize| n > 0)
            .unwrap_or_else(|| MIN_BATCH_POINTS.max(super::simd::packet_points()))
    })
}

/// Narrowest batch the scheduler cuts for `floor` (see [`MIN_BATCH_POINTS`]).
fn min_width(options: &SampledOptions, floor: usize) -> usize {
    floor.min(options.batch_points).max(1)
}

/// `RUSTRED_SAMPLED_FIRST` (0 / unset: half of batch_points).
fn first_round() -> usize {
    #[cfg(test)]
    if let Some(n) = FIRST_TEST.with(std::cell::Cell::get) {
        return n;
    }
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("RUSTRED_SAMPLED_FIRST")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    })
}

/// Astra A/B (E): `RUSTRED_SAMPLED_WIDE=<points>`: when the first round of the
/// first prime does not converge, the next round draws at least this many
/// points (wide speculation; cheap low-degree keys converge in the first round
/// and never pay it). 0 / unset: the quarter growth only.
fn wide_floor() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("RUSTRED_SAMPLED_WIDE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    })
}

/// How the replay batches of a round are cut and run (memlow3): the
/// threads, the bound on the points held by the batches running together,
/// and the narrowest and widest batch. Without a bound it is the historical
/// rule (batches between the narrowest width and `batch_points`, filling
/// whole waves of the threads).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Schedule {
    threads: usize,
    /// Most points of the batches running at the same time.
    bound: Option<usize>,
    narrowest: usize,
    widest: usize,
    /// `batch_points`, and the points of one vector instruction (1: scalar).
    largest: usize,
    packet: usize,
}

impl Schedule {
    fn new(options: &SampledOptions, threads: usize, bound: Option<usize>) -> Self {
        Self::with_floor(
            options,
            threads,
            bound,
            min_width_floor(),
            super::simd::packet_points(),
        )
    }

    /// The schedule with `floor` as the narrowest batch and `packet` points
    /// per vector instruction (tests: independent of the machine).
    fn with_floor(
        options: &SampledOptions,
        threads: usize,
        bound: Option<usize>,
        floor: usize,
        packet: usize,
    ) -> Self {
        let threads = threads.max(1);
        let mut narrowest = min_width(options, floor);
        let mut widest = options.batch_points.max(1);
        if let Some(bound) = bound {
            let bound = bound.max(1);
            // A bound below the narrowest batch narrows the batches.
            narrowest = narrowest.min(bound);
            let lanes = threads.min(bound / narrowest).max(1);
            // Batches narrow enough for the lanes to share the bound.
            widest = widest.min((bound / lanes).max(narrowest));
        }
        Self {
            threads,
            bound,
            narrowest,
            widest,
            largest: options.batch_points.max(1),
            packet: packet.max(1),
        }
    }

    /// Width of the batches that cut `points` (of each of the `primes` primes
    /// of a round) into `batches`: with vector kernels a whole number of
    /// packets (a batch of 9-15 points pays a scalar tail; measured on an
    /// EPYC 9654: 2.1-3.0 ns per op and point at 8-64 points against
    /// 10.9-13.4 scalar): the packet multiple below or above the even cut,
    /// whichever takes fewer waves of the running batches times points per
    /// batch (the wider on a tie), and never wider than the lanes' share of
    /// the bound (`widest`). (Rounding up past `widest` made a 27-point
    /// bound run one 16-point batch at a time instead of three of 8.)
    fn width(&self, points: usize, batches: usize, primes: usize) -> usize {
        let width = points.div_ceil(batches.max(1)).max(1);
        if self.packet <= 1 || width <= self.packet || width % self.packet == 0 {
            return width;
        }
        let down = width / self.packet * self.packet;
        let up = down + self.packet;
        let waves_points =
            |w: usize| (points.div_ceil(w) * primes.max(1)).div_ceil(self.running(w)) * w;
        if up <= self.widest && waves_points(up) <= waves_points(down) {
            up
        } else {
            down
        }
    }

    /// Batches that can run together: the threads, or fewer under the bound.
    fn lanes(&self) -> usize {
        match self.bound {
            None => self.threads,
            Some(bound) => self.threads.min(bound / self.narrowest).max(1),
        }
    }

    /// Batches for `points` points of one prime when `primes` primes share a
    /// round: at most `widest` and at least `narrowest` points each, filling
    /// whole waves of the lanes when possible.
    fn batches(&self, points: usize, primes: usize) -> usize {
        let lanes = self.lanes();
        let at_least = points.div_ceil(self.widest).max(1);
        let at_most = (points / self.narrowest).max(at_least);
        let waves = (at_least * primes).div_ceil(lanes);
        (waves * lanes).div_ceil(primes).clamp(at_least, at_most)
    }

    /// Batches allowed to run at once when the widest one holds `width`
    /// points: the threads, or what the bound leaves room for (at least one).
    fn running(&self, width: usize) -> usize {
        match self.bound {
            None => self.threads,
            Some(bound) => self.threads.min(bound / width.max(1)).max(1),
        }
    }
}

/// memlow3: `RUSTRED_REPLAY_ROUND_LOG=1` writes one stderr line per replay
/// round (batches, widths, points, how many run at once, the bound).
fn round_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RUSTRED_REPLAY_ROUND_LOG").is_ok_and(|v| v == "1"))
}

/// Seed salt of the verification points.
const VERIFICATION_POINTS_SALT: u64 = 0x7665_7269_6670;

/// Resumable sampled replay: every completed replay batch of a request with a
/// resume directory is appended to `<dir>/samples.jsonl` as soon as it is done
/// (batch 6; before, the batches of a round were appended when the whole round
/// had returned, so a stop inside a round lost them all) (prime, points,
/// finite mask, cancellation checks, the value of every output column), each
/// line bound to the request's final saved state (`binding`: BLAKE3 of the
/// state's own digest and the seed) and carrying its own BLAKE3. A restarted
/// replay re-imports the points instead of replaying them: a job whose points
/// are all stored is not replayed; the values enter the interpolation exactly
/// as fresh ones (and the lift's verification prime stays). A line of another
/// binding, or an altered line, is refused (hard error naming the file).
/// The binding also tells the composed lift from the raw terminals' lift
/// ([`store_binding`], review W7): both write the same file (the raw lift
/// runs after a composed one that failed closed), and each skips the other's
/// lines, never importing composed values as terminal values or the other
/// way round. The raw binding is the one of batch 5 and before, so their
/// stores restart; a composed line written before batch 6 carries it too and
/// is the one case still imported by the raw lift (the verification prime
/// checks its result).
///
/// Failure handling (third gate): a write or fsync error of the store stops
/// the replay loudly, naming the file, with the store and the saved state
/// kept (a restart re-imports what was stored); so does a low disk
/// (`RUSTRED_RESUME_DISK_MIN_GB`, default 50, or the `RUSTRED_DISK_LOW_FLAG`
/// file) before a batch is appended. A final line without its newline (a
/// torn write) is dropped at open, logged, and cut from the file.
///
/// Limits: re-import is per point, but a replay job is re-imported only when
/// ALL its points are stored, so a restart with another batch size or thread
/// count replays the partially stored jobs in full. The line digests are
/// integrity checks against damage, not authentication: a forged value with
/// a recomputed digest is used (the lift's verification prime still checks
/// the result).
pub(super) struct PointStore {
    path: std::path::PathBuf,
    binding: String,
    /// (prime, x) -> (finite, value per output column).
    points: std::collections::HashMap<(u64, u64), (bool, Vec<u64>)>,
    pub(super) imported: usize,
    /// Batches appended by this process (test hook).
    appended: usize,
    /// The test hook `RUSTRED_SAMPLED_STOP_AFTER=<n>`, read at open: the
    /// replay stops as soon as this process has stored `n` batches, inside a
    /// round as a host stop or a memory bound would (batch 6; before, at the
    /// end of the round that stored the n-th batch).
    stop_after: Option<usize>,
    /// Low-disk rule, read at open: minimum free GB and the flag file.
    disk_min_gb: u64,
    disk_flag: Option<std::path::PathBuf>,
    /// An append of this process failed: every later append is refused
    /// (batch 6, review G2). The workers of a round append concurrently, so
    /// without it a short write could be followed by another worker's
    /// complete line: the torn line would then sit in the middle of the
    /// store, which open() refuses, instead of at its end, which open()
    /// drops.
    failed: bool,
}

impl PointStore {
    /// `binding` is this lift's ([`store_binding`]); lines bound to `other`
    /// (the same request's other lift) are skipped, not imported.
    pub(super) fn open(
        dir: &std::path::Path,
        binding: [u8; 32],
        other: Option<[u8; 32]>,
    ) -> Result<Self, ReductionError> {
        let path = dir.join("samples.jsonl");
        let binding = blake3::Hash::from_bytes(binding).to_hex().to_string();
        let other = other.map(|other| blake3::Hash::from_bytes(other).to_hex().to_string());
        let mut skipped = 0usize;
        let mut points = std::collections::HashMap::new();
        // A missing store is empty; any other read error is refused (a store
        // that exists but cannot be read is never taken as empty).
        let read = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                let message = format!("sample store {}: cannot be read: {e}", path.display());
                super::super::resume::storage_stop(&message);
                return Err(super::error(message));
            }
        };
        if let Some(bytes) = read {
            // A torn tail (a short write: the final line lacks its newline)
            // is dropped and cut from the file before new lines are appended.
            let complete = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
            if complete < bytes.len() {
                eprintln!(
                    "rustred replay: sample store {}: dropped a torn final line ({} bytes without a newline)",
                    path.display(),
                    bytes.len() - complete
                );
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .and_then(|file| {
                        file.set_len(complete as u64)?;
                        file.sync_data()
                    })
                    .map_err(|e| {
                        let message = format!(
                            "sample store {}: cannot cut its torn final line: {e}",
                            path.display()
                        );
                        super::super::resume::storage_stop(&message);
                        super::error(message)
                    })?;
            }
            let text = String::from_utf8_lossy(&bytes[..complete]);
            for (n, line) in text.lines().enumerate() {
                let refuse = |why: &str| {
                    super::error(format!(
                        "sample store {} refused at line {}: {why}",
                        path.display(),
                        n + 1
                    ))
                };
                let Some((body, digest)) = line.rsplit_once("\t") else {
                    return Err(refuse("no line digest"));
                };
                if blake3::hash(body.as_bytes()).to_hex().as_str() != digest {
                    return Err(refuse("altered (line digest mismatch)"));
                }
                let record: serde_json::Value =
                    serde_json::from_str(body).map_err(|e| refuse(&e.to_string()))?;
                if record["binding"].as_str() != Some(binding.as_str()) {
                    if other.is_some() && record["binding"].as_str() == other.as_deref() {
                        skipped += 1;
                        continue;
                    }
                    return Err(refuse("written for another record (binding mismatch)"));
                }
                let prime = record["prime"].as_u64().ok_or_else(|| refuse("prime"))?;
                let xs: Vec<u64> = serde_json::from_value(record["points"].clone())
                    .map_err(|e| refuse(&e.to_string()))?;
                let finite: Vec<bool> = serde_json::from_value(record["finite"].clone())
                    .map_err(|e| refuse(&e.to_string()))?;
                let values: Vec<Vec<u64>> = serde_json::from_value(record["values"].clone())
                    .map_err(|e| refuse(&e.to_string()))?;
                for (j, &x) in xs.iter().enumerate() {
                    let column: Vec<u64> = values.iter().map(|row| row[j]).collect();
                    points.insert((prime, x), (finite[j], column));
                }
            }
        }
        if skipped > 0 {
            eprintln!(
                "rustred replay: sample store {}: {skipped} lines of the request's other lift \
                 (composed outputs / raw terminals) skipped, not imported",
                path.display()
            );
        }
        Ok(Self {
            path,
            binding,
            points,
            imported: 0,
            appended: 0,
            stop_after: stop_after_setting(),
            disk_min_gb: std::env::var("RUSTRED_RESUME_DISK_MIN_GB")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(50),
            disk_flag: std::env::var_os("RUSTRED_DISK_LOW_FLAG").map(std::path::PathBuf::from),
            failed: false,
        })
    }

    /// The batch of `points` if every point is stored.
    fn lookup(&mut self, field: &Zp64, points: &[Fe], columns: &[usize]) -> Option<ReplayBatch> {
        let prime = field.get_prime();
        let width = points.len();
        let rows = columns.iter().max().map_or(0, |m| m + 1);
        let mut values = vec![field.zero(); rows * width];
        let mut good = vec![true; width];
        for (j, x) in points.iter().enumerate() {
            let (finite, column) = self.points.get(&(prime, field::to_u64(field, x)))?;
            good[j] = *finite;
            for (&slot, &value) in columns.iter().zip(column) {
                values[slot * width + j] = field.to_element(value);
            }
        }
        self.imported += width;
        Some(ReplayBatch {
            values,
            good,
            cancel_checks: 0,
        })
    }

    fn append(
        &mut self,
        field: &Zp64,
        points: &[Fe],
        batch: &ReplayBatch,
        columns: &[usize],
    ) -> Result<(), ReductionError> {
        if self.failed {
            return Err(super::error(format!(
                "sample store {}: not appended after an earlier failed append; the store and the \
                 saved state are kept, restart to resume",
                self.path.display()
            )));
        }
        if let Some(dir) = self.path.parent()
            && store_disk_low(dir, self.disk_min_gb, self.disk_flag.as_deref())
        {
            self.failed = true;
            let message = format!(
                "sample store {}: stopped on low disk before appending (RUSTRED_RESUME_DISK_MIN_GB / \
                 RUSTRED_DISK_LOW_FLAG); the store and the saved state are kept, restart to resume",
                self.path.display()
            );
            super::super::resume::storage_stop(&message);
            return Err(super::error(message));
        }
        let width = points.len();
        let prime = field.get_prime();
        let xs: Vec<u64> = points.iter().map(|x| field::to_u64(field, x)).collect();
        let values: Vec<Vec<u64>> = columns
            .iter()
            .map(|&slot| {
                (0..width)
                    .map(|j| field::to_u64(field, &batch.values[slot * width + j]))
                    .collect()
            })
            .collect();
        let body = serde_json::json!({
            "binding": self.binding, "prime": prime, "points": xs, "finite": batch.good,
            "cancel_checks": batch.cancel_checks, "values": values,
        })
        .to_string();
        for (j, &x) in xs.iter().enumerate() {
            self.points.insert(
                (prime, x),
                (batch.good[j], values.iter().map(|row| row[j]).collect()),
            );
        }
        let line = format!("{body}\t{}\n", blake3::hash(body.as_bytes()).to_hex());
        use std::io::Write;
        let created = !self.path.exists();
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut file| {
                file.write_all(line.as_bytes())?;
                file.sync_data()?;
                // a new store's directory entry is made durable too
                if created && let Some(dir) = self.path.parent() {
                    std::fs::File::open(dir)?.sync_all()?;
                }
                Ok(())
            });
        if let Err(e) = written {
            self.failed = true;
            let message = format!(
                "sample store {}: write failed: {e}; the store and the saved state are kept \
                 (a torn final line is dropped at restart), restart to resume",
                self.path.display()
            );
            super::super::resume::storage_stop(&message);
            return Err(super::error(message));
        }
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: the stop-after hook of the stores opened on this thread
    /// (replaces `RUSTRED_SAMPLED_STOP_AFTER`, which every test of the process
    /// would read).
    pub(crate) static STOP_AFTER_TEST: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    /// Tests: `RUSTRED_SAMPLED_FIRST` of the reconstructions run on this
    /// thread (the variable is read once per process).
    pub(crate) static FIRST_TEST: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// The binding of a request's sample store: BLAKE3 of the request's final
/// saved state's own digest (`own`) and the seed, and for a composed lift a
/// marker (review W7: the composed lift and its raw fallback write the same
/// file, and a line holds the values of the lift's own output columns, which
/// differ). The raw binding is unchanged since batch 5.
pub(super) fn store_binding(own: &[u8], seed: u64, composed: bool) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"rustred.sampled-points.v1");
    hasher.update(own);
    hasher.update(&seed.to_le_bytes());
    if composed {
        hasher.update(b"composed-outputs");
    }
    *hasher.finalize().as_bytes()
}

/// The test hook `RUSTRED_SAMPLED_STOP_AFTER=<n>` (see [`PointStore`]).
fn stop_after_setting() -> Option<usize> {
    #[cfg(test)]
    if let Some(n) = STOP_AFTER_TEST.with(std::cell::Cell::get) {
        return Some(n);
    }
    std::env::var("RUSTRED_SAMPLED_STOP_AFTER")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
}

/// The store's filesystem has less than `RUSTRED_RESUME_DISK_MIN_GB` (default
/// 50) GB available, or `RUSTRED_DISK_LOW_FLAG` names an existing file (the
/// same rule as memfix's `resume::disk_low`; to be merged into it).
fn store_disk_low(dir: &std::path::Path, min_gb: u64, flag: Option<&std::path::Path>) -> bool {
    if flag.is_some_and(std::path::Path::exists) {
        return true;
    }
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: statvfs on a NUL-terminated path into a zeroed struct.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64) < min_gb.saturating_mul(1 << 30)
}

/// A sampled shard (`RUSTRED_SAMPLED_SHARD=k/N`, off by default): a resumed
/// request whose first reconstruction prime is closed in its sample store
/// replays and stores only its share of the later primes and never lifts.
///
/// The lift consumes the primes of its reconstruction stream strictly in
/// stream order, and a prime's points come from a generator seeded by the
/// prime, so the points a full run replays at a prime do not depend on which
/// process replays them. Shard `k` of `N` takes the stream primes of index
/// `i > d` with `i mod N = k`, `d` being the prime that discovered the degrees
/// (index 0 unless the first ones were unusable). It sizes every prime's draw
/// from the degrees of prime `d`, read back from the store, as a full run
/// does, and stores every replayed batch at once (bound like the main job's:
/// the saved state's own digest and the seed). It stops after
/// `RUSTRED_SAMPLED_SHARD_PRIMES=<m>` primes (required, at least 1) or,
/// between rounds, when the file `RUSTRED_SAMPLED_SHARD_STOP=<path>` exists,
/// and then fails the request with a message saying what it stored (no row).
/// A replay-only resume of the main directory with the shards'
/// `samples.jsonl` appended to its own imports their points, reconstructs,
/// verifies and writes the row; it replays any point it still lacks itself.
///
/// Refused, each with its reason: at the request's start (before any walk
/// and before the trace is opened, [`shard_start`]) a malformed value,
/// `k >= N`, a missing or malformed `RUSTRED_SAMPLED_SHARD_PRIMES`, a request
/// without a resume directory or without a saved state in it; at the lift a
/// lift that is not the sampled replay, and a store in which any point of
/// the first prime's rounds is missing (the first prime is still open:
/// nothing is replayed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Shard {
    pub(crate) index: usize,
    pub(crate) count: usize,
    /// At most this many primes (`RUSTRED_SAMPLED_SHARD_PRIMES`, required).
    pub(crate) primes: usize,
    /// Stop between rounds once this file exists (`RUSTRED_SAMPLED_SHARD_STOP`).
    pub(crate) stop: Option<std::path::PathBuf>,
}

impl Shard {
    /// `k/N` with `0 <= k < N`.
    pub(crate) fn parse(value: &str) -> Result<(usize, usize), String> {
        let refused = |why: &str| format!("RUSTRED_SAMPLED_SHARD={value:?}: {why}");
        let (k, n) = value
            .split_once('/')
            .ok_or_else(|| refused("expected k/N (shard k of N, 0 <= k < N)"))?;
        let k: usize = k
            .trim()
            .parse()
            .map_err(|_| refused("k is not a non-negative integer"))?;
        let n: usize = n
            .trim()
            .parse()
            .map_err(|_| refused("N is not a positive integer"))?;
        if n == 0 {
            return Err(refused("N must be at least 1"));
        }
        if k >= n {
            return Err(refused("k must be below N (shards 0 .. N-1)"));
        }
        Ok((k, n))
    }

    fn from_values(
        shard: Option<&str>,
        primes: Option<&str>,
        stop: Option<std::ffi::OsString>,
    ) -> Result<Option<Self>, String> {
        // Unset or empty: no shard (the default).
        let Some(shard) = shard.filter(|shard| !shard.is_empty()) else {
            return Ok(None);
        };
        let (index, count) = Self::parse(shard)?;
        // Required: without it a shard would take its share of every prime
        // the stream allows (months at the largest keys).
        let primes = match primes.map(str::trim) {
            None | Some("") => {
                return Err(format!(
                    "RUSTRED_SAMPLED_SHARD={shard:?} needs RUSTRED_SAMPLED_SHARD_PRIMES=<m>: the number \
                     of primes this shard replays (at least 1)"
                ));
            }
            Some(text) => match text.parse::<usize>() {
                Ok(primes) if primes >= 1 => primes,
                _ => {
                    return Err(format!(
                        "RUSTRED_SAMPLED_SHARD_PRIMES={text:?}: expected a number of primes, at least 1"
                    ));
                }
            },
        };
        Ok(Some(Self {
            index,
            count,
            primes,
            stop: stop.filter(|s| !s.is_empty()).map(std::path::PathBuf::from),
        }))
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: the shard setting of the requests run on this thread, or its
    /// refusal (replaces `RUSTRED_SAMPLED_SHARD*`, read by every test of the
    /// process).
    pub(crate) static SHARD_TEST: std::cell::RefCell<Option<Result<Shard, String>>> =
        const { std::cell::RefCell::new(None) };
}

/// The shard setting (see [`Shard`]); `Ok(None)` without
/// `RUSTRED_SAMPLED_SHARD` (the default: nothing changes).
pub(crate) fn shard_setting() -> Result<Option<Shard>, String> {
    #[cfg(test)]
    if let Some(shard) = SHARD_TEST.with(|shard| shard.borrow().clone()) {
        return shard.map(Some);
    }
    Shard::from_values(
        std::env::var("RUSTRED_SAMPLED_SHARD").ok().as_deref(),
        std::env::var("RUSTRED_SAMPLED_SHARD_PRIMES")
            .ok()
            .as_deref(),
        std::env::var_os("RUSTRED_SAMPLED_SHARD_STOP"),
    )
}

/// replay-io-simd-u32 Option E: a prime-1 point shard
/// (`RUSTRED_SAMPLED_PRIME1_SHARD=k/N` with `RUSTRED_SAMPLED_PRIME1_POINTS=<total>`,
/// off by default): a resumed request whose walk has ended replays and stores
/// only its slice `[k·total/N, (k+1)·total/N)` of the first `total` points
/// the lift draws at the first prime of its reconstruction stream (stream
/// index 0), and never lifts. The points of a prime come from a generator
/// seeded by the seed and the prime and are drawn in one sequence over the
/// rounds, so the first `total` points of the main job's degree discovery
/// are these, whichever process replays them; the batches are stored with
/// the main job's binding (the same saved state, seed and lift). Like
/// `RUSTRED_SAMPLED_SHARD` it runs from a copy of the main job's resume
/// directory (its trace may be one read-only file linked into every copy:
/// a shard opens it read-only), ends with a summary error and writes no row;
/// a replay-only resume of the main directory with the shards'
/// `samples.jsonl` appended to its own imports the points (a batch is
/// imported when all its points are stored) and replays the rest itself.
/// Refused at the request's start like a shard (malformed values, `k >= N`,
/// `total` missing or below `N`, both shard kinds at once, no resume
/// directory or saved state, a state saved before the walk's end).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Prime1Shard {
    pub(crate) index: usize,
    pub(crate) count: usize,
    /// The first points of the first prime shared by the shards.
    pub(crate) points: usize,
}

impl Prime1Shard {
    fn from_values(
        shard: Option<&str>,
        points: Option<&str>,
        other: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let Some(shard) = shard.map(str::trim).filter(|shard| !shard.is_empty()) else {
            return Ok(None);
        };
        let (index, count) = Shard::parse(shard).map_err(|why| {
            why.replacen("RUSTRED_SAMPLED_SHARD=", "RUSTRED_SAMPLED_PRIME1_SHARD=", 1)
        })?;
        if other.is_some_and(|other| !other.trim().is_empty()) {
            return Err(format!(
                "RUSTRED_SAMPLED_PRIME1_SHARD={shard:?} and RUSTRED_SAMPLED_SHARD exclude each other \
                 (a prime-1 shard replays points of the first prime only)"
            ));
        }
        let text = points.map(str::trim).unwrap_or("");
        let points = text.parse::<usize>().ok().filter(|&n| n >= count).ok_or_else(|| {
            format!(
                "RUSTRED_SAMPLED_PRIME1_SHARD={shard:?} needs RUSTRED_SAMPLED_PRIME1_POINTS=<total>: the \
                 number of first-prime points the shards share, at least N = {count} (got {text:?})"
            )
        })?;
        Ok(Some(Self {
            index,
            count,
            points,
        }))
    }

    /// The points `[from, to)` of the first `points` this shard replays.
    pub(crate) fn range(&self) -> (usize, usize) {
        (
            self.index * self.points / self.count,
            (self.index + 1) * self.points / self.count,
        )
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: the prime-1 shard setting of this thread (replaces the variables).
    pub(crate) static PRIME1_TEST: std::cell::RefCell<Option<Result<Prime1Shard, String>>> =
        const { std::cell::RefCell::new(None) };
}

/// The prime-1 shard setting (see [`Prime1Shard`]); `Ok(None)` without
/// `RUSTRED_SAMPLED_PRIME1_SHARD` (the default).
pub(crate) fn prime1_shard_setting() -> Result<Option<Prime1Shard>, String> {
    #[cfg(test)]
    if let Some(shard) = PRIME1_TEST.with(|shard| shard.borrow().clone()) {
        return shard.map(Some);
    }
    Prime1Shard::from_values(
        std::env::var("RUSTRED_SAMPLED_PRIME1_SHARD").ok().as_deref(),
        std::env::var("RUSTRED_SAMPLED_PRIME1_POINTS").ok().as_deref(),
        std::env::var("RUSTRED_SAMPLED_SHARD").ok().as_deref(),
    )
}

/// Either kind of shard is set: the request only replays (its trace is
/// opened read-only and never cut).
pub(crate) fn any_shard() -> Result<bool, String> {
    Ok(shard_setting()?.is_some() || prime1_shard_setting()?.is_some())
}

/// A request's start under `RUSTRED_SAMPLED_SHARD` (without it: nothing).
/// The same for a prime-1 shard (`RUSTRED_SAMPLED_PRIME1_SHARD`, Option E).
/// A shard only replays, from a copy of the main job's resume directory, so
/// it is refused here, before any walk and before its trace is opened, when
/// the setting is malformed, when the scheduler does not continue a saved
/// state (`resumes` false), or when the request has no resume directory
/// (`dir`) or no saved state in it (a copy under another request's name
/// would otherwise walk the key from zero), or (walk-resume-a) when that
/// state was saved before the walk's end (a mid-walk state of a walk of
/// `phases` phases: a shard would walk on from it over a trace it may not
/// extend). Otherwise one line on stderr says that the request runs as a
/// shard.
pub(crate) fn shard_start(
    resumes: bool,
    phases: usize,
    dir: impl FnOnce() -> Option<std::path::PathBuf>,
) -> Result<(), ReductionError> {
    let shard = shard_setting().map_err(error)?;
    let prime1 = prime1_shard_setting().map_err(error)?;
    let name = match (&shard, &prime1) {
        (Some(shard), _) => format!("sampled shard {}/{}", shard.index, shard.count),
        (None, Some(prime1)) => format!("sampled prime-1 shard {}/{}", prime1.index, prime1.count),
        (None, None) => return Ok(()),
    };
    let refused = |why: String| error(format!("{name} refused before any walk: {why}"));
    if !resumes {
        return Err(refused(
            "this scheduler (the layered mode) does not continue a saved state".to_owned(),
        ));
    }
    let Some(dir) = dir() else {
        return Err(refused(
            "the request has no resume directory holding its saved state (RUSTRED_RESUME_DIR); a \
             shard starts from a copy of the main job's"
                .to_owned(),
        ));
    };
    if !dir.join("state.bin").exists() {
        return Err(refused(format!(
            "no saved state in {} (nothing was walked or written); a shard starts from a copy of the \
             main job's resume directory, under the same request directory name",
            dir.display()
        )));
    }
    // walk-resume-a: only the final state (saved after the last phase) is a
    // replay's start; a state saved inside or after an earlier phase would
    // be walked on. A header that cannot be read is left to the restore,
    // which refuses it with its reason.
    // The refusal is a storage stop (gate point 2): the request stays
    // retryable (exit 3 in reduce-files, no row written) instead of
    // recording the error as its output.
    if let Some(saved) = super::super::resume::saved_phase(&dir.join("state.bin"))
        && saved + 1 < phases
    {
        let message = format!(
            "{name} refused before any walk: the state in {} was saved during the walk \
             (after phase {saved} of phases 0..{}), not at its end; a shard replays only a walk that \
             has ended: let the main job finish its walk first",
            dir.display(),
            phases.saturating_sub(1)
        );
        super::super::resume::storage_stop(&message);
        return Err(error(message));
    }
    let Some(shard) = shard else {
        let prime1 = prime1.expect("a prime-1 shard");
        let (from, to) = prime1.range();
        eprintln!(
            "rustred replay: {name} of {}: continues its saved state, replays and stores the points \
             {from}..{to} of the first {} drawn at the first prime (stream index 0); it never lifts \
             and writes no row",
            dir.display(),
            prime1.points
        );
        return Ok(());
    };
    eprintln!(
        "rustred replay: sampled shard {k}/{n} of {}: continues its saved state, replays and stores \
         at most {m} primes of the stream indices i > d with i mod {n} = {k} (d: the first prime's \
         index, read back from the store), stop file {}; it never lifts and writes no row",
        dir.display(),
        shard
            .stop
            .as_deref()
            .map_or_else(|| "none".to_owned(), |p| p.display().to_string()),
        k = shard.index,
        n = shard.count,
        m = shard.primes,
    );
    Ok(())
}

pub(super) struct SampledSource<'a> {
    /// Resumable replay (requests with a resume directory).
    store: Option<std::sync::Mutex<PointStore>>,
    trace: &'a Trace,
    /// Terminal accumulator slot of every output terminal.
    slots: &'a [usize],
    structure: Arc<()>,
    options: SampledOptions,
    seed: u64,
    /// Points per prime once the first image fixed the degrees.
    needed: Option<usize>,
    /// Terminal composition applied at every sample point before the
    /// interpolation: the outputs are then the composed outputs.
    compose: Option<&'a Program>,
    /// `0..outputs`: the value rows of composed replay batches.
    identity: Vec<usize>,
    /// memlow3: most points held by the replay batches running together
    /// (`None`: no bound).
    bound: Option<usize>,
    /// opcount1 S1 (see [`KnownMode`]): the switch (or its refusal), the kept
    /// denominator of every output after the first prime, and every output's
    /// Thiele nodes at the first prime (the need after a refutation).
    known_mode: Result<KnownMode, String>,
    known: Vec<Option<KnownDenominator>>,
    first_nodes: Vec<usize>,
    /// A shard reading back its first prime: every point must come from the
    /// store; a point that would be replayed refuses the shard instead.
    stored_only: bool,
    /// A shard replaying its primes: the primes of which a batch was
    /// replayed (the others were read back from the store). `None` outside a
    /// shard.
    shard_replayed: Option<std::sync::Mutex<HashSet<u64>>>,
    /// replay-recon-opt T3 (see [`FreezeMode`]): the switch (or its refusal),
    /// the frozen numerator rationals of every output (learned from the lift
    /// before a round), and the outputs whose frozen values were refuted
    /// (never frozen again).
    freeze_mode: Result<FreezeMode, String>,
    frozen: Vec<Option<Vec<Option<Rational>>>>,
    /// T3b: per output without a kept denominator, the lift's numerator
    /// degree and the non-leading coefficients of its frozen monic
    /// denominator.
    frozen_denominators: Vec<Option<(usize, Vec<Rational>)>>,
    /// T3c: per output kept with a lifted non-split part, its non-leading
    /// coefficients (the kept denominator is S1's roots times it), and the
    /// parts still lifting.
    rests: Vec<Option<Vec<(usize, Vec<Rational>)>>>,
    pending: Vec<Option<PendingRest>>,
    /// Option B (see [`FactorRestMode`]): the switch (or its refusal), and
    /// per output whether its kept denominator holds learned factors (B1).
    factor_rest: Result<FactorRestMode, String>,
    learned: Vec<bool>,
    /// B2: outputs whose partly known denominator was refuted (not used
    /// again).
    no_partial: Vec<bool>,
    /// B3: per output, the normalization of its images (fixed at the first
    /// prime; `None`: the monic `f`).
    scales: Vec<Option<Scale>>,
    /// B4: per output, whether its frozen values hold some a frozen scalar
    /// denominator supplied (learned with them).
    reused: Vec<bool>,
    /// B5: per output, the Taylor form of its numerator learned from the
    /// lift (in `f`'s normalization), and whether one was refuted (none
    /// again).
    taylor: Vec<Option<Taylor>>,
    no_taylor: Vec<bool>,
    /// T3: outputs whose frozen numerator values were refuted (never frozen
    /// again), and whose frozen denominator was refuted (T3b never again).
    unfreezable: Vec<bool>,
    no_frozen_denominator: Vec<bool>,
    /// Tests: values of the outputs at the points of a prime, in place of
    /// the trace's replay (the reconstruction harness).
    #[cfg(test)]
    oracle: Option<Oracle<'a>>,
}

/// Tests: an oracle in place of the replay of the trace.
#[cfg(test)]
pub(super) type Oracle<'a> = Arc<dyn Fn(&Zp64, &[Fe]) -> Result<ReplayBatch, ReplayError> + Send + Sync + 'a>;

impl<'a> SampledSource<'a> {
    pub fn new(
        trace: &'a Trace,
        slots: &'a [usize],
        options: SampledOptions,
        seed: u64,
        compose: Option<&'a Program>,
        store: Option<PointStore>,
        bound: Option<usize>,
    ) -> Self {
        let known_mode = KnownMode::from_env();
        let freeze_mode = FreezeMode::with_known(FreezeMode::from_env(), &known_mode);
        let factor_rest =
            FactorRestMode::with_freeze(FactorRestMode::from_env(), &freeze_mode, &known_mode);
        Self {
            store: store.map(std::sync::Mutex::new),
            trace,
            slots,
            structure: Arc::new(()),
            options,
            seed,
            needed: None,
            compose,
            identity: compose.map_or(vec![], |program| (0..program.outputs()).collect()),
            bound,
            known_mode,
            known: vec![],
            first_nodes: vec![],
            stored_only: false,
            shard_replayed: None,
            freeze_mode,
            frozen: vec![],
            frozen_denominators: vec![],
            rests: vec![],
            pending: vec![],
            factor_rest,
            learned: vec![],
            no_partial: vec![],
            scales: vec![],
            reused: vec![],
            taylor: vec![],
            no_taylor: vec![],
            unfreezable: vec![],
            no_frozen_denominator: vec![],
            #[cfg(test)]
            oracle: None,
        }
    }

    /// Option B: the switch's setting (off when refused: a refusal stops the
    /// request in [`ImageSource::images`] first).
    fn factor_mode(&self) -> FactorRestMode {
        self.factor_rest.clone().unwrap_or(FactorRestMode::Off)
    }

    /// T3: frozen coefficients are learned and used.
    fn freezing(&self) -> bool {
        matches!(self.freeze_mode, Ok(FreezeMode::On | FreezeMode::Mutate))
    }

    /// The nodes output `t` needs at a later prime in `state` (T3).
    fn need_of(&self, t: usize, state: &Interpolation) -> usize {
        match state {
            Interpolation::Frozen { solve, .. } => solve.unknown.len(),
            Interpolation::Shifted { solve, .. } => solve.unknowns,
            Interpolation::Known { limit, .. } | Interpolation::Partial { limit, .. } => *limit,
            Interpolation::Thiele(_) | Interpolation::FellBack(_) => {
                self.first_nodes.get(t).copied().unwrap_or(0)
            }
        }
    }

    /// S1: the interpolation of output `t` at a prime after the first one.
    fn interpolation(&self, t: usize, f: &Zp64) -> Interpolation {
        match self.known.get(t) {
            Some(Some(known)) => {
                let Some(denominator) = self.kept_modulo(t, known, f) else {
                    return Interpolation::Thiele(Thiele::new(f));
                };
                let limit = known.numerator_degree + 1;
                // T3: frozen numerator coefficients (learned from the lift).
                let frozen = match self.frozen.get(t) {
                    Some(Some(values)) => {
                        FrozenSolve::new(f, values, self.freeze_mode == Ok(FreezeMode::Mutate))
                    }
                    _ => None,
                };
                // B5: a Taylor form leaving fewer unknowns than the frozen
                // solve (or S1).
                let unfrozen = frozen.as_ref().map_or(limit, |solve| solve.unknown.len());
                if let Some(Some(taylor)) = self.taylor.get(t)
                    && taylor.unknowns() < unfrozen
                    && let Some(solve) = ShiftedSolve::new(f, taylor)
                {
                    return Interpolation::Shifted {
                        solve,
                        denominator,
                        limit,
                    };
                }
                if let Some(solve) = frozen {
                    return Interpolation::Frozen {
                        solve,
                        denominator,
                        limit,
                    };
                }
                Interpolation::Known {
                    newton: Newton::new(),
                    denominator,
                    limit,
                }
            }
            _ => self
                .frozen_interpolation(t, f)
                .or_else(|| self.partial_interpolation(t, f))
                .unwrap_or_else(|| Interpolation::Thiele(Thiele::new(f))),
        }
    }

    /// Option B (B2): the interpolation of `value x K` for output `t`, whose
    /// rest still lifts, with a known part `K` of positive degree (`None`
    /// otherwise, or when the prime divides a learned coefficient's
    /// denominator; `K` moved by one with `mutate`).
    fn partial_interpolation(&self, t: usize, f: &Zp64) -> Option<Interpolation> {
        let mode = self.factor_mode();
        if !mode.on() || factor_stages() < 2 || self.no_partial.get(t).copied().unwrap_or(false) {
            return None;
        }
        let pending = self.pending.get(t)?.as_ref()?;
        let mut known = pending.known_modulo(f)?;
        if known.len() <= 1 {
            return None;
        }
        if mode.mutates(2) {
            // K + 1 is coprime to K: `value x (K + 1)` exceeds the bounds.
            known[0] = f.add(&known[0], &f.one());
        }
        let (n, m) = (pending.numerator_degree, pending.unknown_degree());
        Some(Interpolation::Partial {
            solve: Cauchy::new(f, n, m),
            known,
            limit: n + m + 1,
        })
    }

    /// Option B (B3): the normalization of output `t` after the first prime:
    /// its kept denominator (S1's roots times the lifted parts), or S1's
    /// roots times the learned factors of a rest still lifting (`mutate`:
    /// moved by one).
    fn scale_of(&self, t: usize) -> Option<Scale> {
        let known = match (self.known.get(t), self.pending.get(t)) {
            (Some(Some(known)), _) => {
                let mut product = known.over_q();
                if let Some(Some(parts)) = self.rests.get(t) {
                    for (j, lower) in parts {
                        let mut part = lower.clone();
                        part.push(Rational::one());
                        for _ in 0..*j {
                            product = q_mul(&product, &part);
                        }
                    }
                }
                product
            }
            (_, Some(Some(pending))) => pending.known_over_q(),
            _ => return None,
        };
        let mut scale = Scale::of(&known)?;
        if self.factor_mode().mutates(3) {
            // K + 1 does not divide the denominator.
            scale.k[0] = &scale.k[0] + &Integer::one();
        }
        Some(scale)
    }

    /// The kept denominator of output `t` modulo `f`: S1's roots, times the
    /// lifted non-split part (T3c; `None` when the prime divides one of its
    /// denominators; moved by one with `mutate`).
    fn kept_modulo(&self, t: usize, known: &KnownDenominator, f: &Zp64) -> Option<Poly> {
        let mut product = known.modulo(f);
        let Some(Some(parts)) = self.rests.get(t) else {
            return Some(product);
        };
        for (k, (j, part)) in parts.iter().enumerate() {
            let mut part: Poly = part
                .iter()
                .map(|r| {
                    let d = field::reduce(f, r.denominator_ref());
                    (!f.is_zero(&d)).then(|| f.div(&field::reduce(f, r.numerator_ref()), &d))
                })
                .collect::<Option<Poly>>()?;
            part.push(f.one());
            if k == 0 && self.freeze_mode == Ok(FreezeMode::Mutate) {
                // s + 1 is coprime to s
                part[0] = f.add(&part[0], &f.one());
            }
            for _ in 0..*j {
                product = poly_mul(f, &product, &part);
            }
        }
        Some(product)
    }

    /// The degree of the kept denominator of output `t` (S1 and T3c).
    fn kept_degree(&self, t: usize, known: &KnownDenominator) -> usize {
        known.degree()
            + self
                .rests
                .get(t)
                .and_then(Option::as_ref)
                .map_or(0, |parts| parts.iter().map(|(j, part)| j * part.len()).sum())
    }

    /// T3c: output `t`'s non-split part is lifted: keep its denominator.
    fn promote(&mut self, t: usize, rest: Vec<(usize, Vec<Rational>)>) {
        let Some(pending) = self.pending.get_mut(t).and_then(Option::take) else {
            return;
        };
        if let Some(slot) = self.learned.get_mut(t) {
            *slot = pending.learned().0;
        }
        self.known[t] = Some(KnownDenominator {
            roots: pending.roots,
            numerator_degree: pending.numerator_degree,
        });
        self.rests[t] = Some(rest);
    }

    /// T3c: absorb the non-split parts of the converged images of a call;
    /// the outputs promoted.
    fn absorb_rests(&mut self, samples: &[PrimeSamples<'a>], states: &[Interpolation], usable: &[bool]) -> usize {
        let terminals = self.outputs();
        let mut promoted = 0;
        // B1: images divided by learned factors, and refused by one.
        let (mut divided, mut refused) = (0, 0);
        for (i, sample) in samples.iter().enumerate() {
            if !usable.get(i).copied().unwrap_or(false) {
                continue;
            }
            let f = &sample.field;
            for t in 0..terminals {
                let Some(Some(pending)) = self.pending.get_mut(t) else {
                    continue;
                };
                let Some((numerator, denominator)) = states[i * terminals + t].result(f) else {
                    continue;
                };
                let factored = pending.learned().0;
                let rest = match pending.rest_of(f, &numerator, &denominator) {
                    Ok(rest) => rest,
                    Err(refusal) => {
                        if factored && refusal == RestRefusal::Factor {
                            divided += 1;
                            refused += 1;
                        }
                        continue;
                    }
                };
                if factored {
                    divided += 1;
                }
                if let Some(rationals) = pending.absorb(f.get_prime(), &rest) {
                    self.promote(t, rationals);
                    promoted += 1;
                }
            }
        }
        if self.factor_mode().on() {
            self.factor_count(divided, refused);
            eprintln!(
                "rustred sampled: learned denominator factors (B1{}): {refused} of {divided} images \
                 refused by a learned factor",
                if self.factor_mode() == FactorRestMode::Mutate {
                    ", MUTATED"
                } else {
                    ""
                }
            );
        }
        promoted
    }

    /// Option B: count learned-factor uses and refutations (tests).
    fn factor_count(&self, used: usize, refuted: usize) {
        #[cfg(test)]
        FACTOR_COUNTS_TEST.with(|c| {
            let (u, r) = c.get();
            c.set((u + used, r + refuted));
        });
        let _ = (used, refuted);
    }

    /// T3b: the interpolation of output `t` (no kept denominator) with its
    /// frozen denominator modulo this prime; `None` without one, or when the
    /// prime divides a frozen value's denominator.
    fn frozen_interpolation(&self, t: usize, f: &Zp64) -> Option<Interpolation> {
        let (numerator_degree, lower) = self.frozen_denominators.get(t)?.as_ref()?;
        let mut denominator: Poly = lower
            .iter()
            .map(|r| {
                let d = field::reduce(f, r.denominator_ref());
                (!f.is_zero(&d)).then(|| f.div(&field::reduce(f, r.numerator_ref()), &d))
            })
            .collect::<Option<Poly>>()?;
        denominator.push(f.one());
        if self.freeze_mode == Ok(FreezeMode::Mutate) {
            // D + 1 is coprime to D; a constant D becomes x + 1: `value x D`
            // is then no polynomial of the lift's numerator degree.
            if denominator.len() == 1 {
                denominator.insert(0, f.one());
            } else {
                denominator[0] = f.add(&denominator[0], &f.one());
            }
        }
        let limit = numerator_degree + 1;
        if let Some(Some(values)) = self.frozen.get(t)
            && let Some(solve) = FrozenSolve::new(f, values, false)
        {
            return Some(Interpolation::Frozen {
                solve,
                denominator,
                limit,
            });
        }
        Some(Interpolation::Known {
            newton: Newton::new(),
            denominator,
            limit,
        })
    }

    /// T3: how `state` (of output `t`) starts from frozen values:
    /// [`FROM_SOLVE`] (a frozen solve), [`FROM_DENOMINATOR`] (S1's Newton on
    /// a frozen denominator, T3b, or on a lifted non-split part, T3c),
    /// [`FROM_TAYLOR`] (B5's shifted solve) or 0.
    fn frozen_kind(&self, t: usize, state: &Interpolation) -> u8 {
        match state {
            Interpolation::Frozen { .. } => FROM_SOLVE,
            Interpolation::Shifted { .. } => FROM_TAYLOR,
            Interpolation::Known { .. }
                if self.known.get(t).is_some_and(Option::is_none)
                    || self.rests.get(t).is_some_and(Option::is_some) =>
            {
                FROM_DENOMINATOR
            }
            _ => 0,
        }
    }

    /// S1: keep the denominators that split at the first prime (see
    /// [`KnownMode`]); the nodes a later prime needs per output.
    fn keep_denominators(
        &mut self,
        f: &Zp64,
        states: &[Interpolation],
        mode: KnownMode,
    ) -> Vec<usize> {
        let mut seen = vec![];
        // T3c (with T3 on): the non-split parts start lifting at this prime
        // (Option B, B1: divided by their learned factors).
        let freezing = self.freezing();
        let factor = self.factor_mode();
        let mut pending: Vec<Option<PendingRest>> = Vec::new();
        self.known = states
            .iter()
            .map(|state| {
                pending.push(None);
                let (numerator, denominator) = state.result(f)?;
                if numerator.is_empty() {
                    return Some(KnownDenominator {
                        roots: vec![],
                        numerator_degree: 0,
                    });
                }
                let (mut roots, rest) = split_with_rest(f, &denominator, &mut seen);
                if rest.len() > 1 {
                    if freezing {
                        *pending.last_mut().expect("pushed") = Some(PendingRest::new_factored(
                            f,
                            roots,
                            numerator.len() - 1,
                            &rest,
                            factor,
                        ));
                    }
                    return None;
                }
                if mode == KnownMode::Mutate {
                    match roots.first_mut() {
                        Some(root) => root.0 += 1,
                        None => roots.push((1, 1, 1)),
                    }
                }
                Some(KnownDenominator {
                    roots,
                    numerator_degree: numerator.len() - 1,
                })
            })
            .collect();
        #[cfg(test)]
        RECON_COUNTS_TEST.with(|c| {
            let (kept, used, refuted) = c.get();
            c.set((kept + self.known.iter().filter(|k| k.is_some()).count(), used, refuted));
        });
        // T3c: a non-split part may reconstruct from the first prime alone.
        self.rests = vec![None; self.known.len()];
        self.learned = vec![false; self.known.len()];
        self.no_partial = vec![false; self.known.len()];
        self.pending = pending;
        let pending_rests = self.pending.iter().flatten().count();
        if factor.on() {
            let learned: Vec<(bool, bool)> = self
                .pending
                .iter()
                .flatten()
                .map(PendingRest::learned)
                .collect();
            eprintln!(
                "rustred sampled: learned denominator factors (B1{}): {} of {pending_rests} non-split parts \
                 learned small factors at the first prime, {} of them completely",
                if factor == FactorRestMode::Mutate {
                    ", MUTATED"
                } else {
                    ""
                },
                learned.iter().filter(|l| l.0).count(),
                learned.iter().filter(|l| l.0 && l.1).count(),
            );
        }
        let mut promoted = 0;
        for t in 0..self.pending.len() {
            if let Some(rest) = self.pending[t].as_ref().and_then(PendingRest::reconstruct) {
                self.promote(t, rest);
                promoted += 1;
            }
        }
        if freezing {
            eprintln!(
                "rustred sampled: non-split denominator parts (T3c): {pending_rests} outputs lift theirs; \
                 {promoted} reconstructed from the first prime"
            );
        }
        // B3: the normalization of every output's images from this prime on.
        self.scales = if factor.on() && factor_stages() >= 3 {
            (0..self.known.len()).map(|t| self.scale_of(t)).collect()
        } else {
            vec![]
        };
        if !self.scales.is_empty() {
            let scaled: Vec<&Scale> = self.scales.iter().flatten().collect();
            eprintln!(
                "rustred sampled: reduced normalization (B3{}): {} of {} outputs lifted as f K (K of degree \
                 {} at most)",
                if factor == FactorRestMode::Mutate {
                    ", MUTATED"
                } else {
                    ""
                },
                scaled.len(),
                self.scales.len(),
                scaled.iter().map(|s| s.degree()).max().unwrap_or(0),
            );
        }
        let need: Vec<usize> = self
            .known
            .iter()
            .zip(&self.first_nodes)
            .map(|(known, &nodes)| known.as_ref().map_or(nodes, |k| k.numerator_degree + 1))
            .collect();
        eprintln!(
            "rustred sampled: known denominators ({}): {} of {} outputs split into small rational roots at the \
             first prime ({} distinct roots); points per prime {} (Thiele {})",
            if mode == KnownMode::Mutate {
                "S1, MUTATED"
            } else {
                "S1"
            },
            self.known.iter().filter(|k| k.is_some()).count(),
            self.known.len(),
            seen.len(),
            need.iter().max().copied().unwrap_or(0) + self.checks(),
            self.first_nodes.iter().max().copied().unwrap_or(0) + self.checks(),
        );
        need
    }

    /// The schedule of the replay batches on `threads` workers.
    fn schedule(&self, threads: usize) -> Schedule {
        Schedule::new(&self.options, threads, self.bound)
    }

    /// Interpolated outputs: the terminals, or the composed outputs.
    fn outputs(&self) -> usize {
        self.compose.map_or(self.slots.len(), Program::outputs)
    }

    /// Row of every output in the value tables of the replay batches.
    fn columns(&self) -> &[usize] {
        if self.compose.is_some() {
            &self.identity
        } else {
            self.slots
        }
    }

    fn prime_samples(&self, prime: u64) -> PrimeSamples<'a> {
        PrimeSamples::new(prime, self.seed, self.outputs(), self.compose)
    }

    /// The structure of every image: fixed by the recording.
    pub fn structure(&self) -> &Arc<()> {
        &self.structure
    }

    fn checks(&self) -> usize {
        self.options.verification_points
    }

    fn points_budget(&self, samples: &PrimeSamples, count: usize) -> Result<(), ReductionError> {
        if samples.drawn + count > self.options.max_points_per_prime {
            return Err(error(format!(
                "modular reconstruction needs more than {} points per prime",
                self.options.max_points_per_prime
            )));
        }
        Ok(())
    }

    /// Replay `jobs`; `None` marks a prime dividing a constant denominator.
    /// Composing jobs return the composed outputs' values (rows `0..outputs`)
    /// and mark the poles of composition coefficients as bad points.
    fn replay(
        &self,
        jobs: Vec<Job<'a>>,
        executor: &Executor,
        statistics: &mut ModularStatistics,
        store: Option<&std::sync::Mutex<PointStore>>,
    ) -> Result<Vec<(usize, Vec<Fe>, Option<ReplayBatch>)>, ReductionError> {
        let started = Instant::now();
        let trace = self.trace;
        let slots = self.slots;
        // memlow3: no more batches at once than the bound on the points in
        // flight allows (all of them, up to the threads, without a bound).
        let widest = jobs.iter().map(|job| job.points.len()).max().unwrap_or(1);
        let running = self.schedule(executor.threads()).running(widest);
        if round_log() {
            eprintln!(
                "rustred replay round: {} batches of {}-{} points ({} points), at most {} running, bound {}",
                jobs.len(),
                jobs.iter().map(|job| job.points.len()).min().unwrap_or(0),
                widest,
                jobs.iter().map(|job| job.points.len()).sum::<usize>(),
                running.min(executor.threads()),
                self.bound.map_or("none".to_owned(), |b| b.to_string()),
            );
        }
        let in_flight = std::sync::atomic::AtomicUsize::new(0);
        let most = std::sync::atomic::AtomicUsize::new(0);
        let columns = self.columns();
        #[cfg(test)]
        let oracle = &self.oracle;
        let stopped = std::sync::atomic::AtomicBool::new(false);
        // A replayed job: composed, stored, and returned with its CPU seconds.
        let finish = |job: Job<'a>, mut result: Result<ReplayBatch, ReplayError>, replayed: f64| {
            use std::sync::atomic::Ordering;
            let begun = super::CpuClock::Thread.seconds();
            if let (Ok(batch), Some(program)) = (&mut result, &job.program) {
                let width = job.points.len();
                let values = &batch.values;
                let composed = program.apply(
                    &job.points,
                    |t| &values[slots[t] * width..(slots[t] + 1) * width],
                    &mut batch.good,
                );
                batch.values = composed;
            }
            let composed = super::CpuClock::Thread.seconds() - begun;
            // Batch 6: a resumable replay stores every batch as soon as it is
            // done, not when its round has returned: a stop inside a round
            // keeps the batches finished before it.
            let stored = match (store, &result) {
                (Some(store), Ok(batch)) => Some(
                    store
                        .lock()
                        .map_err(|_| error("sample store poisoned"))
                        .and_then(|mut store| {
                            let reached = |store: &PointStore| {
                                store.stop_after.is_some_and(|n| store.appended >= n)
                            };
                            if reached(&store) {
                                stopped.store(true, Ordering::SeqCst);
                                return Ok(());
                            }
                            // A store error stops the round (review G2 / W8):
                            // no further batch is computed or appended.
                            if let Err(error) =
                                store.append(&job.field, &job.points, batch, columns)
                            {
                                stopped.store(true, Ordering::SeqCst);
                                return Err(error);
                            }
                            store.appended += 1;
                            if reached(&store) {
                                stopped.store(true, Ordering::SeqCst);
                            }
                            Ok(())
                        }),
                ),
                _ => None,
            };
            (
                job.owner,
                job.points,
                Some(result),
                replayed,
                composed,
                stored,
            )
        };
        // replay-recon-opt (tests): an oracle replaces the replay, so never the shared stream.
        #[cfg(test)]
        let shared = super::lane::shared_stream() && jobs.len() > 1 && oracle.is_none();
        #[cfg(not(test))]
        let shared = super::lane::shared_stream() && jobs.len() > 1;
        let results = if shared {
            // replay-io-simd-u32 Option A (RUSTRED_REPLAY_SHARED_STREAM=1):
            // the jobs in waves of the batches running together, each wave in
            // lockstep over one read of the ops (`lane::replay_lockstep`);
            // the same batches, composed and stored in job order.
            let lanes = running.min(executor.threads()).max(1);
            let mut queue = jobs.into_iter().peekable();
            let mut waves = Vec::new();
            while queue.peek().is_some() {
                waves.push(queue.by_ref().take(lanes).collect::<Vec<Job<'a>>>());
            }
            let budget = executor.budget().clone();
            executor
                .map_bounded(waves, 1, |wave: Vec<Job<'a>>| {
                    use std::sync::atomic::Ordering;
                    if stopped.load(Ordering::SeqCst) {
                        return wave
                            .into_iter()
                            .map(|job| (job.owner, job.points, None, 0.0, 0.0, None))
                            .collect::<Vec<_>>();
                    }
                    let width: usize = wave.iter().map(|job| job.points.len()).sum();
                    let now = in_flight.fetch_add(width, Ordering::SeqCst) + width;
                    most.fetch_max(now, Ordering::SeqCst);
                    let batches: Vec<(&Zp64, &[Fe])> = wave
                        .iter()
                        .map(|job| (&job.field, &job.points[..]))
                        .collect();
                    let replayed = super::lane::replay_lockstep(trace, &batches, &budget);
                    drop(batches);
                    in_flight.fetch_sub(width, Ordering::SeqCst);
                    wave.into_iter()
                        .zip(replayed)
                        .map(|(job, (result, cpu))| {
                            // The stop-after hook fired: later jobs are dropped.
                            if stopped.load(Ordering::SeqCst) {
                                return (job.owner, job.points, None, 0.0, 0.0, None);
                            }
                            finish(job, result, cpu)
                        })
                        .collect()
                })?
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        } else {
            executor.map_bounded(jobs, running, |job| {
                use std::sync::atomic::Ordering;
                // The stop-after hook fired: the round's other jobs are not run.
                if stopped.load(Ordering::SeqCst) {
                    return (job.owner, job.points, None, 0.0, 0.0, None);
                }
                let width = job.points.len();
                let now = in_flight.fetch_add(width, Ordering::SeqCst) + width;
                most.fetch_max(now, Ordering::SeqCst);
                // EN-3: the job runs on this thread alone: its thread CPU.
                let begun = super::CpuClock::Thread.seconds();
                // replay-recon-opt (tests): the reconstruction harness's oracle in place of the replay.
                #[cfg(test)]
                let result = match oracle {
                    Some(oracle) => oracle(&job.field, &job.points),
                    None => replay(trace, &job.field, &job.points),
                };
                #[cfg(not(test))]
                let result = replay(trace, &job.field, &job.points);
                in_flight.fetch_sub(width, Ordering::SeqCst);
                let replayed = super::CpuClock::Thread.seconds() - begun;
                finish(job, result, replayed)
            })?
        };
        statistics.replay_seconds += started.elapsed().as_secs_f64();
        statistics.replay_points_in_flight =
            statistics.replay_points_in_flight.max(most.into_inner());
        let mut output = Vec::with_capacity(results.len());
        for (owner, points, result, cpu, composed, stored) in results {
            if let Some(Err(stored)) = stored {
                return Err(stored);
            }
            // Not run: the stop-after hook had fired.
            let Some(result) = result else {
                continue;
            };
            statistics.replay_cpu_seconds += cpu;
            statistics.composition_cpu_seconds += composed;
            statistics.batches += 1;
            statistics.points_replayed += points.len();
            match result {
                Ok(batch) => {
                    statistics.cancel_checks += batch.cancel_checks;
                    output.push((owner, points, Some(batch)));
                }
                Err(ReplayError::BadPrime) => output.push((owner, points, None)),
                Err(ReplayError::ZeroDecision) => {
                    return Err(error(super::ZERO_DECISION_REPLAY));
                }
                Err(ReplayError::Stopped(stopped)) => return Err(stopped.into()),
            }
        }
        if stopped.into_inner() {
            let appended = store
                .and_then(|store| store.lock().ok().map(|store| store.appended))
                .unwrap_or(0);
            return Err(error(format!(
                "stopped after {appended} stored replay batches (RUSTRED_SAMPLED_STOP_AFTER)"
            )));
        }
        Ok(output)
    }

    /// Sample every prime of `requests` (`(prime index, points)`), feed the
    /// interpolations and return the primes whose interpolation is not done.
    fn sample_round(
        &self,
        samples: &mut [PrimeSamples<'a>],
        states: &mut [Interpolation],
        usable: &mut [bool],
        requests: &[(usize, usize)],
        executor: &Executor,
        statistics: &mut ModularStatistics,
    ) -> Result<Vec<usize>, ReductionError> {
        let terminals = self.outputs();
        let mut jobs = vec![];
        for &(owner, count) in requests {
            if samples[owner].unusable {
                usable[owner] = false;
                continue;
            }
            self.points_budget(&samples[owner], count)?;
            let mut points = samples[owner].fresh_points(count);
            let schedule = self.schedule(executor.threads());
            let width = schedule.width(
                count,
                schedule.batches(count, requests.len()),
                requests.len(),
            );
            while !points.is_empty() {
                let rest = points.split_off(width.min(points.len()));
                jobs.push(Job {
                    owner,
                    field: samples[owner].field.clone(),
                    points: std::mem::replace(&mut points, rest),
                    program: samples[owner].program.clone(),
                });
            }
        }
        // Resumable replay: stored batches are re-imported, not replayed.
        let mut imported = vec![];
        if let Some(store) = &self.store {
            let mut store = store
                .lock()
                .map_err(|_| super::error("sample store poisoned"))?;
            let columns = self.columns();
            jobs.retain(|job| match store.lookup(&job.field, &job.points, columns) {
                Some(batch) => {
                    imported.push((job.owner, job.points.clone(), Some(batch)));
                    false
                }
                None => true,
            });
            // A shard's first prime: read back, never replayed.
            if self.stored_only && !jobs.is_empty() {
                return Err(error(format!(
                    "sampled shard refused: the first prime is still open: {} of the points its rounds \
                     draw are not in the sample store {} (nothing was replayed); run the main job until its \
                     first prime closes, then start the shards from a copy of its resume directory",
                    jobs.iter().map(|job| job.points.len()).sum::<usize>(),
                    store.path.display()
                )));
            }
        }
        if self.stored_only && self.store.is_none() {
            return Err(error("sampled shard refused: no sample store"));
        }
        // A shard counts the primes it replays (the others it read back).
        if let Some(replayed) = &self.shard_replayed {
            replayed
                .lock()
                .map_err(|_| error("sampled shard: prime count poisoned"))?
                .extend(jobs.iter().map(|job| job.field.get_prime()));
        }
        // The replay stores each batch when it is done (and stops at the
        // stop-after hook), the store kept for the restart.
        let mut replayed = self.replay(jobs, executor, statistics, self.store.as_ref())?;
        if !imported.is_empty() {
            eprintln!(
                "rustred replay: {} stored batches ({} points) re-imported, {} replayed",
                imported.len(),
                imported
                    .iter()
                    .map(|(_, points, _)| points.len())
                    .sum::<usize>(),
                replayed.len()
            );
        }
        imported.append(&mut replayed);
        for (owner, points, batch) in imported {
            match batch {
                Some(batch) if usable[owner] => {
                    samples[owner].absorb(&points, &batch, self.columns(), statistics)
                }
                Some(_) => {}
                None => usable[owner] = false,
            }
        }
        let active: Vec<bool> = (0..samples.len())
            .map(|i| usable[i] && requests.iter().any(|(owner, _)| *owner == i))
            .collect();
        let checks = self.checks();
        let interpolation = Instant::now();
        let samples = &*samples;
        let done = executor.map_mut(states, |index, state| {
            let (owner, t) = (index / terminals, index % terminals);
            if !active[owner] {
                return true;
            }
            let sample = &samples[owner];
            state.feed(&sample.field, &sample.xs, &sample.ys[t], checks)
        })?;
        statistics.interpolation_seconds += interpolation.elapsed().as_secs_f64();
        Ok((0..samples.len())
            .filter(|&owner| {
                active[owner] && done[owner * terminals..(owner + 1) * terminals].contains(&false)
            })
            .collect())
    }

    fn images_of(
        &self,
        samples: &[PrimeSamples<'a>],
        states: Vec<Interpolation>,
        usable: &[bool],
    ) -> Vec<Option<PrimeImages<()>>> {
        let terminals = self.outputs();
        let mut states = states.into_iter();
        // B3: images of scaled outputs as `g = f K_int`; uses, and primes
        // where `K` does not divide the denominator.
        let (mut used, mut refuted) = (0, 0);
        let images = samples
            .iter()
            .zip(usable)
            .map(|(sample, usable)| {
                let f = &sample.field;
                let mut unusable = false;
                let images: Vec<_> = states
                    .by_ref()
                    .take(terminals)
                    .enumerate()
                    .map(|(t, state)| {
                        let (numerator, denominator) = state.result(f).unwrap_or_default();
                        let Some(scale) = self.scales.get(t).and_then(Option::as_ref) else {
                            return image_from(f, &numerator, &denominator);
                        };
                        if numerator.is_empty() || !usable {
                            return image_from(f, &numerator, &denominator);
                        }
                        let Some(k) = scale.modulo(f) else {
                            unusable = true;
                            return image_from(f, &numerator, &denominator);
                        };
                        used += 1;
                        if !field::quot_rem(f, &denominator, &k).1.is_empty() {
                            refuted += 1;
                        }
                        let (numerator, denominator) =
                            reduced_known(f, &poly_mul(f, &numerator, &k), &denominator);
                        image_from(f, &numerator, &denominator)
                    })
                    .collect();
                (*usable && !unusable).then(|| PrimeImages {
                    structure: self.structure.clone(),
                    terminals: images,
                })
            })
            .collect();
        if !self.scales.is_empty() {
            self.factor_count(used, refuted);
            #[cfg(test)]
            SCALE_COUNTS_TEST.with(|c| {
                let (u, r) = c.get();
                c.set((u + used, r + refuted));
            });
            eprintln!(
                "rustred sampled: reduced normalization (B3): K does not divide the denominator at {refuted} \
                 of {used} output-primes"
            );
        }
        images
    }

    /// memlow3 (b), a measurement hook (off by default):
    /// `RUSTRED_REPLAY_WIDTH_BENCH=<w,w,...>` replays the whole trace, before
    /// the first image, at every width `w` with `c` batches at once for each
    /// `c` of `RUSTRED_REPLAY_WIDTH_BENCH_JOBS=<c,c,...>` (default 1; a pair
    /// with `c x w` above `RUSTRED_REPLAY_WIDTH_BENCH_MAX_POINTS`, default 256,
    /// is skipped), at fresh points of a prime of its own (the images are not
    /// touched), and prints one line per pair: wall, seconds per batch, us per
    /// op, ns per op and point, anon memory after the pair.
    /// `RUSTRED_REPLAY_WIDTH_BENCH_EXIT=1` then stops the request (an error).
    ///
    /// replay-io-simd-u32 (A/B arms in one process, same points):
    /// `RUSTRED_REPLAY_WIDTH_BENCH_PAIRS=<c>x<w>,...` replaces the products
    /// of the two lists; `RUSTRED_REPLAY_WIDTH_BENCH_MODES=<mode,...>` runs
    /// every pair once per mode, alternated `RUSTRED_REPLAY_WIDTH_BENCH_REPEAT`
    /// times (default 1): `default` (`replay::replay`, as a request would),
    /// `base` (the default replay, whatever the switches), `lane` (the lane
    /// engine, independent batches, 64-bit words), `u32` (the same on 31-bit
    /// words), `shared` and `u32shared` (the batches in lockstep over one
    /// read of the ops); every mode's batches are compared with the first
    /// mode's (`identical yes/no`). `RUSTRED_REPLAY_WIDTH_BENCH_PRIME_BITS=31`
    /// draws the bench prime in (2³⁰, 2³¹) (the 31-bit modes need it).
    /// `RUSTRED_REPLAY_WIDTH_BENCH_PREFETCH=<ops,...>` and
    /// `RUSTRED_REPLAY_WIDTH_BENCH_HUGEPAGE=<0|1,...>` alternate the prefetch
    /// distance and the huge-page hint (`replay::hugepage`) as further arms;
    /// each line gives the peak `AnonHugePages` of the process during the
    /// arm.
    fn width_bench(&self, executor: &Executor) -> Result<(), ReductionError> {
        let list = |name: &str, default: &str| -> Vec<usize> {
            std::env::var(name)
                .unwrap_or_else(|_| default.to_owned())
                .split(',')
                .filter_map(|item| item.trim().parse().ok())
                .filter(|&n: &usize| n > 0)
                .collect()
        };
        let Ok(text) = std::env::var("RUSTRED_REPLAY_WIDTH_BENCH") else {
            return Ok(());
        };
        let widths = list("RUSTRED_REPLAY_WIDTH_BENCH", &text);
        let jobs = list("RUSTRED_REPLAY_WIDTH_BENCH_JOBS", "1");
        let most = list("RUSTRED_REPLAY_WIDTH_BENCH_MAX_POINTS", "256")
            .first()
            .copied()
            .unwrap_or(256);
        let pairs: Vec<(usize, usize)> = match std::env::var("RUSTRED_REPLAY_WIDTH_BENCH_PAIRS") {
            Ok(text) => text
                .split(',')
                .filter_map(|item| {
                    let (c, w) = item.trim().split_once('x')?;
                    Some((c.trim().parse().ok()?, w.trim().parse().ok()?))
                })
                .filter(|&(c, w): &(usize, usize)| c > 0 && w > 0)
                .collect(),
            Err(_) => jobs
                .iter()
                .flat_map(|&c| widths.iter().map(move |&w| (c, w)))
                .collect(),
        };
        let modes: Vec<String> = std::env::var("RUSTRED_REPLAY_WIDTH_BENCH_MODES")
            .unwrap_or_else(|_| "default".to_owned())
            .split(',')
            .map(|mode| mode.trim().to_owned())
            .filter(|mode| !mode.is_empty())
            .collect();
        if let Some(mode) = modes.iter().find(|mode| {
            !matches!(
                mode.as_str(),
                "default" | "base" | "lane" | "u32" | "shared" | "u32shared"
            )
        }) {
            return Err(error(format!("unknown replay bench mode {mode:?}")));
        }
        let repeat = list("RUSTRED_REPLAY_WIDTH_BENCH_REPEAT", "1")
            .first()
            .copied()
            .unwrap_or(1);
        let start: u64 = if std::env::var("RUSTRED_REPLAY_WIDTH_BENCH_PRIME_BITS").is_ok_and(|v| v.trim() == "31") {
            (1 << 30) + (1 << 20)
        } else {
            (1 << 62) + (1 << 40)
        };
        let prime = symbolica::domains::finite_field::PrimeIteratorU64::new(start)
            .next()
            .ok_or_else(|| error("no bench prime"))?;
        let field = Zp64::new(prime);
        let mut rng = StdRng::seed_from_u64(self.seed ^ 0x6265_6e63_68);
        let ops = self.trace.ops.len().max(1) as f64;
        let trace = self.trace;
        let io = super::ops_io();
        let prefetches: Vec<Option<usize>> = match std::env::var("RUSTRED_REPLAY_WIDTH_BENCH_PREFETCH") {
            Ok(text) => text.split(',').filter_map(|v| v.trim().parse().ok()).map(Some).collect(),
            Err(_) => vec![None],
        };
        let hugepages: Vec<Option<bool>> = match std::env::var("RUSTRED_REPLAY_WIDTH_BENCH_HUGEPAGE") {
            Ok(text) => text
                .split(',')
                .filter_map(|v| match v.trim() {
                    "0" => Some(Some(false)),
                    "1" => Some(Some(true)),
                    _ => None,
                })
                .collect(),
            Err(_) => vec![None],
        };
        let kb = |field: &str| -> u64 {
            std::fs::read_to_string("/proc/self/smaps_rollup")
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find(|l| l.starts_with(field))
                        .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
                })
                .unwrap_or(0)
        };
        for &(c, w) in &pairs {
            if c * w > most {
                eprintln!(
                    "rustred replay bench: width {w}, jobs {c}: skipped ({} points > {most})",
                    c * w
                );
                continue;
            }
            let points: Vec<Vec<Fe>> = (0..c)
                .map(|_| {
                    (0..w)
                        .map(|_| field.to_element(rng.random_range(2..prime)))
                        .collect()
                })
                .collect();
            let mut reference: Option<Vec<Option<(Vec<Fe>, Vec<bool>, usize)>>> = None;
            for round in 0..repeat {
              for &prefetch in &prefetches {
               for &hugepage in &hugepages {
                super::replay::PREFETCH_OVERRIDE.store(
                    prefetch.unwrap_or(usize::MAX),
                    std::sync::atomic::Ordering::Relaxed,
                );
                super::replay::HUGEPAGE_OVERRIDE.store(
                    match hugepage {
                        None => 0,
                        Some(false) => 1,
                        Some(true) => 2,
                    },
                    std::sync::atomic::Ordering::Relaxed,
                );
                for mode in &modes {
                    // the peak AnonHugePages and RssAnon during the arm
                    let sampling = std::sync::atomic::AtomicBool::new(true);
                    let (thp, rss) = (
                        std::sync::atomic::AtomicU64::new(0),
                        std::sync::atomic::AtomicU64::new(0),
                    );
                    let started = Instant::now();
                    let outcome: Vec<(f64, Result<ReplayBatch, ReplayError>)> = std::thread::scope(|scope| {
                    scope.spawn(|| {
                        while sampling.load(std::sync::atomic::Ordering::Relaxed) {
                            thp.fetch_max(kb("AnonHugePages:"), std::sync::atomic::Ordering::Relaxed);
                            rss.fetch_max(kb("Anonymous:"), std::sync::atomic::Ordering::Relaxed);
                            std::thread::sleep(std::time::Duration::from_millis(500));
                        }
                    });
                    let outcome = match mode.as_str() {
                        "shared" | "u32shared" => {
                            let words = if mode == "shared" {
                                super::lane::Words::Wide
                            } else {
                                super::lane::Words::Narrow
                            };
                            let batches: Vec<(&Zp64, &[Fe])> =
                                points.iter().map(|p| (&field, &p[..])).collect();
                            let results = super::lane::replay_lockstep_with(
                                trace,
                                &batches,
                                executor.budget(),
                                io,
                                super::lane::block_ops(),
                                super::lane::ring_blocks(),
                                words,
                            );
                            let wall = started.elapsed().as_secs_f64();
                            Ok(results.into_iter().map(|(result, _)| (wall, result)).collect())
                        }
                        _ => executor.map_bounded(points.clone(), c, |points| {
                            let begun = Instant::now();
                            let result = match mode.as_str() {
                                "base" => super::replay::replay_default(trace, &field, &points),
                                "lane" | "u32" => super::lane::replay_blocks(
                                    trace,
                                    &field,
                                    &points,
                                    io,
                                    super::lane::block_ops(),
                                    if mode == "lane" {
                                        super::lane::Words::Wide
                                    } else {
                                        super::lane::Words::Narrow
                                    },
                                ),
                                _ => replay(trace, &field, &points),
                            };
                            (begun.elapsed().as_secs_f64(), result)
                        }),
                    };
                    sampling.store(false, std::sync::atomic::Ordering::Relaxed);
                    outcome
                    })
                    .map_err(ReductionError::from)?;
                    let wall = started.elapsed().as_secs_f64();
                    let mean = outcome.iter().map(|(s, _)| s).sum::<f64>() / c as f64;
                    let anon = std::fs::read_to_string("/proc/self/status")
                        .ok()
                        .and_then(|s| {
                            s.lines()
                                .find(|l| l.starts_with("RssAnon:"))
                                .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
                        })
                        .unwrap_or(0);
                    let batches: Vec<Option<(Vec<Fe>, Vec<bool>, usize)>> = outcome
                        .into_iter()
                        .map(|(_, result)| {
                            result
                                .ok()
                                .map(|batch| (batch.values, batch.good, batch.cancel_checks))
                        })
                        .collect();
                    let ok = batches.iter().all(Option::is_some);
                    let identical = match &reference {
                        None => {
                            reference = Some(batches);
                            "reference"
                        }
                        Some(reference) if *reference == batches => "yes",
                        Some(_) => "NO",
                    };
                    eprintln!(
                        "rustred replay bench: width {w}, jobs {c}, wall {wall:.3} s, per batch {mean:.3} s, \
                         {:.4} us/op, {:.3} ns/(op point), ok {ok}, anon {:.2} GiB, ops {}, mode {mode}, \
                         io {}, prime bits {}, round {round}, prefetch {}, hugepage {}, peak anon {:.2} GiB, \
                         peak thp {:.2} GiB, identical {identical}",
                        1e6 * mean / ops,
                        1e9 * mean / ops / w as f64,
                        anon as f64 / 1048576.0,
                        self.trace.ops.len(),
                        io.name(),
                        64 - prime.leading_zeros(),
                        super::replay::prefetch_distance(),
                        super::replay::hugepage(),
                        rss.into_inner() as f64 / 1048576.0,
                        thp.into_inner() as f64 / 1048576.0,
                    );
                }
               }
              }
            }
        }
        super::replay::PREFETCH_OVERRIDE.store(usize::MAX, std::sync::atomic::Ordering::Relaxed);
        super::replay::HUGEPAGE_OVERRIDE.store(0, std::sync::atomic::Ordering::Relaxed);
        if std::env::var("RUSTRED_REPLAY_WIDTH_BENCH_EXIT").is_ok_and(|v| v == "1") {
            return Err(error(
                "stopped after the replay width bench (RUSTRED_REPLAY_WIDTH_BENCH_EXIT)",
            ));
        }
        Ok(())
    }

    /// Adaptive degree discovery on one prime.
    fn discover(
        &mut self,
        prime: u64,
        executor: &Executor,
        statistics: &mut ModularStatistics,
    ) -> Result<Option<PrimeImages<()>>, ReductionError> {
        let terminals = self.outputs();
        let mut samples = [self.prime_samples(prime)];
        if samples[0].unusable {
            return Ok(None);
        }
        let mut states: Vec<Interpolation> = (0..terminals)
            .map(|_| Interpolation::Thiele(Thiele::new(&samples[0].field)))
            .collect();
        let mut usable = [true];
        // Without terminals the replays only certify the recorded erasures.
        let start = if terminals == 0 {
            self.checks()
        } else {
            self.options.batch_points / 2
        };
        // RUSTRED_SAMPLED_FIRST=<points>: an explicitly wide first round for a
        // key known to be hard (T241: ~120 points on the first prime).
        let start = start.max(first_round());
        let mut count = start.min(self.options.max_points_per_prime);
        loop {
            let open = self.sample_round(
                &mut samples,
                &mut states,
                &mut usable,
                &[(0, count)],
                executor,
                statistics,
            )?;
            if !usable[0] {
                return Ok(None);
            }
            if open.is_empty() {
                break;
            }
            // Grow by a quarter of the points drawn so far (at least an eighth
            // of a batch), within the budget: a terminal that needs a few
            // points more than the first batch is not replayed at twice its
            // need (vk5l-physrun: 828's channels need ~69 points, doubling
            // replayed 128). The points come from the same seeded generator
            // in the same order, so the converged interpolants are the same.
            // Row E: the wide speculation replaces only the SECOND round (the
            // first one did not converge: the key is not cheap); later rounds
            // grow by a quarter again, so the overshoot stays bounded.
            let wide = if samples[0].drawn == start.min(self.options.max_points_per_prime) {
                wide_floor()
            } else {
                0
            };
            count = (samples[0].drawn / 4)
                .max(self.options.batch_points / 8)
                .max(wide)
                .min(self.options.max_points_per_prime - samples[0].drawn)
                .max(1);
        }
        self.first_nodes = states.iter().map(Interpolation::nodes).collect();
        // S1: with kept denominators a later prime needs the numerator's
        // nodes only (see `KnownMode`).
        let need = match self.known_mode.clone() {
            Ok(mode @ (KnownMode::On | KnownMode::Mutate)) => {
                let field = samples[0].field.clone();
                self.keep_denominators(&field, &states, mode)
            }
            _ => self.first_nodes.clone(),
        };
        let nodes = need.iter().max().copied().unwrap_or(0);
        self.needed = Some((nodes + self.checks()).max(1));
        statistics.points_first_prime = samples[0].drawn;
        statistics.points_per_prime = self.needed.unwrap_or(0);
        Ok(self
            .images_of(&samples, states, &usable)
            .pop()
            .expect("one prime"))
    }

    /// Exactly the needed points for each prime, topped up when necessary.
    fn sample_known(
        &mut self,
        primes: &[u64],
        executor: &Executor,
        statistics: &mut ModularStatistics,
    ) -> Result<Vec<Option<PrimeImages<()>>>, ReductionError> {
        let terminals = self.outputs();
        let s1_needed = self.needed.expect("degrees discovered");
        let mut samples: Vec<PrimeSamples<'a>> = primes
            .iter()
            .map(|prime| self.prime_samples(*prime))
            .collect();
        let mut states: Vec<Interpolation> = samples
            .iter()
            .flat_map(|sample| (0..terminals).map(|t| self.interpolation(t, &sample.field)))
            .collect();
        // T3: the outputs interpolated from frozen values, and the points a
        // prime draws: the most nodes of any output (unfrozen coefficients,
        // S1's or Thiele's need) plus the checks, at most S1's.
        let freezing = self.freezing();
        let frozen_at: Vec<u8> = states
            .iter()
            .enumerate()
            .map(|(index, state)| self.frozen_kind(index % terminals.max(1), state))
            .collect();
        // B2: the outputs interpolated with a partly known denominator.
        let partial_at: Vec<bool> = states
            .iter()
            .map(|state| matches!(state, Interpolation::Partial { .. }))
            .collect();
        // B1: the outputs interpolated with a kept denominator holding learned
        // factors (refuted when they end in Thiele).
        let learned_at: Vec<bool> = frozen_at
            .iter()
            .enumerate()
            .map(|(index, &kind)| {
                let t = index % terminals.max(1);
                kind != 0
                    && self.learned.get(t).copied().unwrap_or(false)
                    && self.rests.get(t).is_some_and(Option::is_some)
            })
            .collect();
        let needed = if freezing {
            let nodes = states
                .iter()
                .enumerate()
                .map(|(index, state)| self.need_of(index % terminals.max(1), state))
                .max()
                .unwrap_or(0);
            (nodes + self.checks()).max(1).min(s1_needed)
        } else {
            s1_needed
        };
        let mut usable = vec![true; primes.len()];
        let mut requests: Vec<(usize, usize)> = (0..primes.len()).map(|i| (i, needed)).collect();
        let top_up = (needed / 8).max(self.checks() + 2);
        while !requests.is_empty() {
            let open = self.sample_round(
                &mut samples,
                &mut states,
                &mut usable,
                &requests,
                executor,
                statistics,
            )?;
            // S1: an output whose kept denominator was refuted needs its
            // first-prime Thiele nodes; the prime is topped up to them at once.
            // T3: an output whose frozen values were refuted needs S1's nodes.
            requests = open
                .into_iter()
                .map(|owner| {
                    let refuted = (0..terminals)
                        .filter_map(|t| match &states[owner * terminals + t] {
                            Interpolation::FellBack(_) => {
                                Some(self.first_nodes.get(t).copied().unwrap_or(0) + self.checks())
                            }
                            Interpolation::Known { limit, .. } if frozen_at[owner * terminals + t] != 0 => {
                                Some(limit + self.checks())
                            }
                            _ => None,
                        })
                        .max()
                        .unwrap_or(0);
                    let missing = refuted.saturating_sub(samples[owner].xs.len());
                    // T3: a refutation tops up exactly to its need (S1's or
                    // the first prime's, within the points S1 draws: a
                    // sharded store holds them all).
                    let more = if freezing && missing > 0 {
                        missing
                    } else {
                        top_up.max(missing)
                    };
                    (owner, more)
                })
                .collect();
        }
        // T3c: the non-split parts absorb this call's images.
        let lifting = self.pending.iter().flatten().count();
        if freezing && lifting > 0 {
            let promoted = self.absorb_rests(&samples, &states, &usable);
            eprintln!(
                "rustred sampled: non-split denominator parts (T3c): {promoted} of {lifting} lifted after \
                 this call's {} primes; {} kept so far",
                primes.len(),
                self.rests.iter().flatten().count()
            );
        }
        // S1: a refuted denominator is not kept for the later primes (those of
        // later calls: the primes of this call kept it; see the module docs on
        // the thread count).
        for (index, state) in states.iter().enumerate() {
            let t = index % terminals.max(1);
            if matches!(state, Interpolation::FellBack(_))
                && let Some(slot) = self.rests.get_mut(t)
            {
                *slot = None;
            }
            if matches!(state, Interpolation::FellBack(_))
                && let Some(slot) = self.known.get_mut(t)
                && slot.take().is_some()
            {
                eprintln!(
                    "rustred sampled: the kept denominator of output {t} was refuted at prime {} \
                     (Thiele from now on)",
                    samples[index / terminals.max(1)].field.get_prime()
                );
            }
        }
        // B2: a partly known denominator refuted at a prime is not used again
        // (from the next call on).
        if partial_at.contains(&true) {
            self.partial_report(&states, &partial_at);
        }
        // T3: frozen values refuted at a prime are not used again (from the
        // next call on, as a refuted kept denominator).
        if freezing {
            self.freeze_report(primes, &states, &frozen_at, &learned_at, needed, s1_needed);
        }
        // A prime needing more nodes than the first one sets the new need.
        let nodes = states.iter().map(Interpolation::nodes).max().unwrap_or(0);
        if nodes + self.checks() > s1_needed {
            self.needed = Some(nodes + self.checks());
            statistics.points_per_prime = statistics.points_per_prime.max(nodes + self.checks());
        }
        Ok(self.images_of(&samples, states, &usable))
    }

    /// B2: drop the refuted known parts for good and report the call.
    fn partial_report(&mut self, states: &[Interpolation], partial_at: &[bool]) {
        let terminals = self.outputs().max(1);
        let used = partial_at.iter().filter(|&&p| p).count();
        let mut refuted = 0;
        for (index, state) in states.iter().enumerate() {
            if partial_at[index] && matches!(state, Interpolation::FellBack(_)) {
                refuted += 1;
                if let Some(slot) = self.no_partial.get_mut(index % terminals) {
                    *slot = true;
                }
            }
        }
        self.factor_count(used, refuted);
        #[cfg(test)]
        PARTIAL_COUNTS_TEST.with(|c| {
            let (u, r) = c.get();
            c.set((u + used, r + refuted));
        });
        eprintln!(
            "rustred sampled: partly known denominators (B2{}): {used} output-primes interpolated value x K \
             with prescribed degrees, {refuted} refuted",
            if self.factor_mode() == FactorRestMode::Mutate {
                ", MUTATED"
            } else {
                ""
            }
        );
    }

    /// T3: drop the refuted frozen values for good and report the call.
    fn freeze_report(
        &mut self,
        primes: &[u64],
        states: &[Interpolation],
        frozen_at: &[u8],
        learned_at: &[bool],
        needed: usize,
        s1_needed: usize,
    ) {
        let terminals = self.outputs().max(1);
        let (mut used, mut refuted) = (0, 0);
        let (mut learned_used, mut learned_refuted) = (0, 0);
        // B4: frozen solves holding values a frozen scalar denominator
        // supplied.
        let (mut reuse_used, mut reuse_refuted) = (0, 0);
        // B5: shifted solves.
        let (mut taylor_used, mut taylor_refuted) = (0, 0);
        for (index, state) in states.iter().enumerate() {
            let kind = frozen_at[index];
            if kind == 0 {
                continue;
            }
            used += 1;
            let t = index % terminals;
            let reusing = kind == FROM_SOLVE && self.reused.get(t).copied().unwrap_or(false);
            // A wrong frozen numerator value: the solve fell back (to S1's
            // Newton, which converged, or further). A wrong frozen or lifted
            // denominator: Thiele (S1's refutation loop has dropped a kept
            // one already).
            let numerator_refuted = kind == FROM_SOLVE && !matches!(state, Interpolation::Frozen { .. });
            let denominator_refuted = matches!(state, Interpolation::FellBack(_));
            // B5: a wrong Taylor form: the shifted solve fell back.
            let form_refuted = kind == FROM_TAYLOR && !matches!(state, Interpolation::Shifted { .. });
            if numerator_refuted || denominator_refuted || form_refuted {
                refuted += 1;
            }
            if kind == FROM_TAYLOR {
                taylor_used += 1;
                if form_refuted {
                    taylor_refuted += 1;
                    if let Some(slot) = self.no_taylor.get_mut(t) {
                        *slot = true;
                    }
                    if let Some(slot) = self.taylor.get_mut(t) {
                        *slot = None;
                    }
                }
            }
            if reusing {
                reuse_used += 1;
                if numerator_refuted {
                    reuse_refuted += 1;
                }
            }
            // B1: a kept denominator holding learned factors was used.
            if learned_at[index] {
                learned_used += 1;
                if denominator_refuted {
                    learned_refuted += 1;
                }
            }
            if numerator_refuted {
                if let Some(slot) = self.unfreezable.get_mut(t) {
                    *slot = true;
                }
                if let Some(slot) = self.frozen.get_mut(t) {
                    *slot = None;
                }
            }
            if denominator_refuted {
                if let Some(slot) = self.no_frozen_denominator.get_mut(t) {
                    *slot = true;
                }
                if let Some(slot) = self.frozen_denominators.get_mut(t) {
                    *slot = None;
                }
                if let Some(slot) = self.rests.get_mut(t) {
                    *slot = None;
                }
            }
        }
        if self.factor_mode().on() {
            self.factor_count(learned_used, learned_refuted);
            eprintln!(
                "rustred sampled: learned denominator factors (B1): kept denominators with learned factors \
                 refuted at {learned_refuted} of {learned_used} output-primes"
            );
        }
        if self.numerator_reuse().denominator {
            self.factor_count(reuse_used, reuse_refuted);
            #[cfg(test)]
            REUSE_SOURCE_COUNTS_TEST.with(|c| {
                let (u, r) = c.get();
                c.set((u + reuse_used, r + reuse_refuted));
            });
            eprintln!(
                "rustred sampled: frozen scalar denominators (B4{}): frozen solves holding reused values \
                 refuted at {reuse_refuted} of {reuse_used} output-primes",
                if self.factor_mode().mutates(4) {
                    ", MUTATED"
                } else {
                    ""
                }
            );
        }
        if self.numerator_reuse().taylor {
            self.factor_count(taylor_used, taylor_refuted);
            #[cfg(test)]
            TAYLOR_SOURCE_COUNTS_TEST.with(|c| {
                let (u, r) = c.get();
                c.set((u + taylor_used, r + taylor_refuted));
            });
            eprintln!(
                "rustred sampled: Taylor-shifted numerators (B5{}): shifted solves refuted at {taylor_refuted} \
                 of {taylor_used} output-primes",
                if self.factor_mode().mutates(5) {
                    ", MUTATED"
                } else {
                    ""
                }
            );
        }
        // The frozen state of the call (first prime's view).
        let unfrozen: Vec<usize> = states
            .iter()
            .take(terminals)
            .enumerate()
            .filter(|&(t, _)| frozen_at[t] != 0)
            .map(|(t, state)| match state {
                Interpolation::Frozen { solve, .. } => solve.unknown.len(),
                Interpolation::Shifted { solve, .. } => solve.unknowns,
                // refuted at the first prime: S1's or Thiele's need
                other => self.need_of(t, other),
            })
            .collect();
        let frozen_denominators = self.frozen_denominators.iter().flatten().count();
        let lifted_rests = self.rests.iter().flatten().count();
        let pending_rests = self.pending.iter().flatten().count();
        let total_coefficients: usize = self
            .known
            .iter()
            .flatten()
            .map(|k| k.numerator_degree + 1)
            .chain(self.frozen_denominators.iter().flatten().map(|(n, _)| n + 1))
            .sum();
        let max_unfrozen = unfrozen.iter().copied().max().unwrap_or(0);
        let total_unfrozen: usize = unfrozen.iter().sum();
        eprintln!(
            "rustred sampled: frozen coefficients ({}): {} primes, {} of {} outputs solve {} of their \
             numerator coefficients (most {} unfrozen of an output; {} numerator coefficients under \
             kept or frozen denominators; {frozen_denominators} frozen denominators, {lifted_rests} lifted \
             non-split parts, {pending_rests} lifting); points per prime {needed} (S1 {s1_needed}); frozen \
             values refuted at {refuted} of {used} output-primes",
            if self.freeze_mode == Ok(FreezeMode::Mutate) {
                "T3, MUTATED"
            } else {
                "T3"
            },
            primes.len(),
            unfrozen.len(),
            terminals,
            total_unfrozen,
            max_unfrozen,
            total_coefficients,
        );
        #[cfg(test)]
        {
            RECON_COUNTS_TEST.with(|c| {
                let (kept, u, r) = c.get();
                c.set((kept, u + used, r + refuted));
            });
            FREEZE_LOG_TEST.with(|log| {
                log.borrow_mut().push(FreezeRound {
                    primes: primes.to_vec(),
                    max_unfrozen,
                    total_unfrozen,
                    total_coefficients,
                    frozen_outputs: unfrozen.len(),
                    frozen_denominators,
                    lifted_rests,
                    pending_rests,
                    needed,
                    s1_needed,
                    used,
                    refuted,
                })
            });
        }
    }

    /// Run as `shard` (see [`Shard`]) over the first `max_primes` primes of
    /// the lift's reconstruction stream. Always an error: its summary when
    /// the shard ended as asked (it never lifts), else the failure.
    pub(super) fn shard(
        &mut self,
        shard: &Shard,
        max_primes: usize,
        executor: &Executor,
        statistics: &mut ModularStatistics,
    ) -> ReductionError {
        let outcome = self.run_shard(shard, max_primes, executor, statistics);
        self.stored_only = false;
        self.shard_replayed = None;
        match outcome {
            Ok(summary) => {
                eprintln!("rustred replay: {summary}");
                error(summary)
            }
            Err(failure) => failure,
        }
    }

    /// Option E: run as a prime-1 point shard (see [`Prime1Shard`]). Always
    /// an error: its summary when it ended as asked (it never lifts), else
    /// the failure.
    pub(super) fn prime1_shard(
        &mut self,
        shard: &Prime1Shard,
        executor: &Executor,
        statistics: &mut ModularStatistics,
    ) -> ReductionError {
        match self.run_prime1_shard(shard, executor, statistics) {
            Ok(summary) => {
                eprintln!("rustred replay: {summary}");
                error(summary)
            }
            Err(failure) => failure,
        }
    }

    fn run_prime1_shard(
        &mut self,
        shard: &Prime1Shard,
        executor: &Executor,
        statistics: &mut ModularStatistics,
    ) -> Result<String, ReductionError> {
        if let Err(refusal) = &self.known_mode {
            return Err(error(refusal.clone()));
        }
        let name = format!("sampled prime-1 shard {}/{}", shard.index, shard.count);
        let path = match &self.store {
            Some(store) => store
                .lock()
                .map_err(|_| error("sample store poisoned"))?
                .path
                .clone(),
            None => {
                return Err(error(format!(
                    "{name} refused: the request has no resume directory holding its saved state \
                     (RUSTRED_RESUME_DIR); a shard starts from a copy of the main job's"
                )));
            }
        };
        let prime = super::lift::reconstruction_primes(self.seed, 1)?[0];
        let mut samples = self.prime_samples(prime);
        if samples.unusable {
            return Ok(format!(
                "{name}: the first prime {prime} (stream index 0) is unusable (a composition \
                 coefficient's denominator vanishes): nothing replayed; no row"
            ));
        }
        self.points_budget(&samples, shard.points)?;
        let mut points = samples.fresh_points(shard.points);
        let (from, to) = shard.range();
        let mut mine: Vec<Fe> = points.drain(from..to).collect();
        let count = mine.len();
        let schedule = self.schedule(executor.threads());
        let width = schedule.width(count, schedule.batches(count, 1), 1).max(1);
        let mut jobs = vec![];
        while !mine.is_empty() {
            let rest = mine.split_off(width.min(mine.len()));
            jobs.push(Job {
                owner: 0,
                field: samples.field.clone(),
                points: std::mem::replace(&mut mine, rest),
                program: samples.program.clone(),
            });
        }
        let batches = jobs.len();
        // A resubmitted shard: the batches already stored are read back.
        let mut read_back = 0;
        if let Some(store) = &self.store {
            let mut store = store.lock().map_err(|_| error("sample store poisoned"))?;
            let columns = self.columns();
            jobs.retain(|job| {
                let stored = store.lookup(&job.field, &job.points, columns).is_some();
                read_back += usize::from(stored);
                !stored
            });
        }
        let replayed = self.replay(jobs, executor, statistics, self.store.as_ref())?;
        let unusable = replayed.iter().any(|(_, _, batch)| batch.is_none());
        let bad: usize = replayed
            .iter()
            .filter_map(|(_, _, batch)| batch.as_ref())
            .map(|batch| batch.good.iter().filter(|good| !**good).count())
            .sum();
        Ok(format!(
            "{name}: points {from}..{to} of the first {} drawn at the first prime {prime} (stream \
             index 0): {} of {batches} batches replayed and stored, {read_back} read back from {} \
             (stored before), {bad} bad points{}; no row: a shard never lifts (append its \
             samples.jsonl to the main resume directory's and resume there)",
            shard.points,
            replayed.len(),
            path.display(),
            if unusable {
                "; the prime divides a constant's denominator (unusable): nothing stored"
            } else {
                ""
            }
        ))
    }

    fn run_shard(
        &mut self,
        shard: &Shard,
        max_primes: usize,
        executor: &Executor,
        statistics: &mut ModularStatistics,
    ) -> Result<String, ReductionError> {
        if let Err(refusal) = &self.known_mode {
            return Err(error(refusal.clone()));
        }
        if let Err(refusal) = &self.freeze_mode {
            return Err(error(refusal.clone()));
        }
        // T3: a shard never lifts, so it learns nothing to freeze; it does not
        // lift non-split parts either (T3c): it draws S1's points, every point
        // a freezing resume of the main job draws (with Option B's learned
        // factors too: they only lower the later primes' points).
        self.freeze_mode = Ok(FreezeMode::Off);
        self.factor_rest = Ok(FactorRestMode::Off);
        let path = match &self.store {
            Some(store) => store
                .lock()
                .map_err(|_| error("sample store poisoned"))?
                .path
                .clone(),
            None => {
                return Err(error(
                    "sampled shard refused: the request has no resume directory holding its saved \
                     state (RUSTRED_RESUME_DIR); a shard starts from a copy of the main job's",
                ));
            }
        };
        let stream = super::lift::reconstruction_primes(self.seed, max_primes)?;
        // The degrees: the prime that discovers them, read back from the
        // store (an unusable prime is skipped, as the lift does).
        self.stored_only = true;
        let mut first = None;
        for (index, &prime) in stream.iter().enumerate() {
            self.discover(prime, executor, statistics)?;
            if self.needed.is_some() {
                first = Some(index);
                break;
            }
        }
        self.stored_only = false;
        let first = first.ok_or_else(|| {
            error(format!(
                "sampled shard refused: no usable prime among the first {max_primes} of the stream"
            ))
        })?;
        let indices: Vec<usize> = (first + 1..stream.len())
            .filter(|index| index % shard.count == shard.index)
            .take(shard.primes)
            .collect();
        let mine: Vec<u64> = indices.iter().map(|&index| stream[index]).collect();
        eprintln!(
            "rustred replay: sampled shard {}/{}: first prime (stream index {first}) read back from {}; \
             replaying {} primes, stream indices {}",
            shard.index,
            shard.count,
            path.display(),
            indices.len(),
            match indices[..] {
                [] => "none".to_owned(),
                [one] => one.to_string(),
                [a, b] => format!("{a}, {b}"),
                [a, b, .., z] => format!("{a}, {b}, ..., {z} (every {})", shard.count),
            }
        );
        // Per prime: replayed (at least one batch), read back (every batch
        // already stored: a resubmitted shard) or unusable.
        let (mut replayed, mut read_back, mut unusable) = (0usize, 0usize, 0usize);
        self.shard_replayed = Some(std::sync::Mutex::new(HashSet::new()));
        let mut rest = &mine[..];
        let mut stopped = false;
        while !rest.is_empty() {
            crate::resources::checkpoint().map_err(ReductionError::from)?;
            if shard.stop.as_deref().is_some_and(std::path::Path::exists) {
                stopped = true;
                break;
            }
            let take = self.round_capacity(executor.threads()).clamp(1, rest.len());
            let (round, tail) = rest.split_at(take);
            let images = self.sample_known(round, executor, statistics)?;
            let touched = match &self.shard_replayed {
                Some(set) => std::mem::take(
                    &mut *set
                        .lock()
                        .map_err(|_| error("sampled shard: prime count poisoned"))?,
                ),
                None => HashSet::new(),
            };
            for (prime, image) in round.iter().zip(&images) {
                match image {
                    None => unusable += 1,
                    Some(_) if touched.contains(prime) => replayed += 1,
                    Some(_) => read_back += 1,
                }
            }
            rest = tail;
        }
        Ok(format!(
            "sampled shard {}/{}: first prime (stream index {first}) read back from {}; {} of the \
             shard's {} primes done: {replayed} replayed and stored, {read_back} read back from the \
             store (stored before), {unusable} unusable{}; no row: a shard never lifts (append its \
             samples.jsonl to the main resume directory's and resume there)",
            shard.index,
            shard.count,
            path.display(),
            replayed + read_back + unusable,
            mine.len(),
            if stopped {
                format!(
                    ", stopped at the stop file {}",
                    shard
                        .stop
                        .as_deref()
                        .map_or_else(String::new, |p| p.display().to_string())
                )
            } else {
                String::new()
            }
        ))
    }
}

impl<'a> ImageSource for SampledSource<'a> {
    type Structure = ();
    type Error = ReductionError;

    fn images(
        &mut self,
        primes: &[u64],
        executor: &Executor,
        statistics: &mut ModularStatistics,
    ) -> Result<Vec<Option<PrimeImages<()>>>, ReductionError> {
        if let Err(refusal) = &self.known_mode {
            return Err(error(refusal.clone()));
        }
        if let Err(refusal) = &self.freeze_mode {
            return Err(error(refusal.clone()));
        }
        if let Err(refusal) = &self.factor_rest {
            return Err(error(refusal.clone()));
        }
        let mut images = Vec::with_capacity(primes.len());
        let mut rest = primes;
        if self.needed.is_none() {
            self.width_bench(executor)?;
        }
        while self.needed.is_none() {
            let Some((first, tail)) = rest.split_first() else {
                break;
            };
            images.push(self.discover(*first, executor, statistics)?);
            rest = tail;
        }
        if !rest.is_empty() {
            images.extend(self.sample_known(rest, executor, statistics)?);
        }
        Ok(images)
    }

    fn wants_frozen(&self) -> bool {
        self.freezing()
    }

    /// B4 and B5 (stages 4 and 5 of Option B, with T3).
    fn numerator_reuse(&self) -> NumeratorReuse {
        let mode = self.factor_mode();
        NumeratorReuse {
            denominator: mode.on() && factor_stages() >= 4 && self.freezing(),
            mutate_denominator: mode.mutates(4),
            taylor: mode.on() && factor_stages() >= 5 && self.freezing(),
            mutate_taylor: mode.mutates(5),
        }
    }

    fn scaled(&self) -> Option<Vec<Option<Vec<Integer>>>> {
        self.scales.iter().any(Option::is_some).then(|| {
            self.scales
                .iter()
                .map(|s| s.as_ref().map(|s| s.k.clone()))
                .collect()
        })
    }

    /// T3: keep the frozen numerator rationals of every output with a kept
    /// denominator whose degrees in the lift are S1's (the lift's numerator
    /// values are then the coefficients of `value x kept denominator`), unless
    /// its frozen values were refuted before.
    ///
    /// T3b: an output without a kept denominator whose monic denominator the
    /// lift froze whole keeps it (and its frozen numerator rationals).
    fn learn(&mut self, frozen: &[Frozen<'_>]) {
        let outputs = self.outputs();
        if !self.freezing() || frozen.len() != outputs || self.known.len() != outputs {
            return;
        }
        // B5: the lift's forms (those of `g` under B3).
        let lifted = frozen;
        // B3: the lift froze the values of `g = f K_int`; S1 / T3 / T3b use
        // `f`'s.
        let unscaled: Vec<(Option<(usize, usize)>, Vec<Option<Rational>>)>;
        let converted: Vec<Frozen<'_>>;
        let frozen = if self.scales.iter().any(Option::is_some) {
            unscaled = (0..outputs)
                .map(|t| match self.scales.get(t).and_then(Option::as_ref) {
                    Some(scale) => unscale_frozen(scale, &frozen[t]),
                    None => (frozen[t].degrees, frozen[t].values.to_vec()),
                })
                .collect();
            converted = unscaled
                .iter()
                .zip(frozen)
                .map(|((degrees, values), original)| Frozen {
                    degrees: *degrees,
                    values,
                    reused: original.reused,
                    taylor: original.taylor,
                })
                .collect();
            &converted[..]
        } else {
            frozen
        };
        self.unfreezable.resize(outputs, false);
        self.no_frozen_denominator.resize(outputs, false);
        self.frozen_denominators = (0..outputs)
            .map(|t| {
                if self.no_frozen_denominator[t] || self.known[t].is_some() {
                    return None;
                }
                let (numerator, denominator) = frozen[t].degrees?;
                let lower = frozen[t]
                    .values
                    .get(numerator + 1..numerator + 1 + denominator)?
                    .iter()
                    .cloned()
                    .collect::<Option<Vec<Rational>>>()?;
                (frozen[t].values.len() == numerator + 1 + denominator).then_some((numerator, lower))
            })
            .collect();
        self.frozen = (0..outputs)
            .map(|t| {
                if self.unfreezable[t] {
                    return None;
                }
                let numerator = match (&self.known[t], &self.frozen_denominators[t]) {
                    (Some(known), _) => {
                        let (numerator, denominator) = frozen[t].degrees?;
                        if numerator != known.numerator_degree
                            || denominator != self.kept_degree(t, known)
                        {
                            return None;
                        }
                        numerator
                    }
                    (None, Some((numerator, _))) => *numerator,
                    (None, None) => return None,
                };
                let values = frozen[t].values.get(..=numerator)?.to_vec();
                values.iter().any(Option::is_some).then_some(values)
            })
            .collect();
        self.reused = (0..outputs)
            .map(|t| self.frozen[t].is_some() && frozen[t].reused > 0)
            .collect();
        // B5: the Taylor forms of the outputs with a kept denominator whose
        // degrees in the lift are S1's, in `f`'s normalization (B3: divided
        // by `lc(K_int)`), unless one was refuted before.
        self.no_taylor.resize(outputs, false);
        self.taylor = (0..outputs)
            .map(|t| {
                let known = self.known[t].as_ref()?;
                let form = lifted[t].taylor?;
                let (numerator, denominator) = frozen[t].degrees?;
                if self.no_taylor[t]
                    || numerator != known.numerator_degree
                    || denominator != self.kept_degree(t, known)
                    || form.power + form.steps.len() != numerator + 1
                {
                    return None;
                }
                Some(match self.scales.get(t).and_then(Option::as_ref) {
                    Some(scale) => form.times(&(&Rational::one() / &scale.lead())),
                    None => form.clone(),
                })
            })
            .collect();
    }

    /// One prime per round while its points can occupy every lane (the
    /// threads, or the batches the bound on the points in flight lets run).
    /// With S1 `needed` is smaller after the first prime, so a round takes
    /// more primes (and a refuted denominator reaches fewer of them: module
    /// docs).
    fn round_capacity(&self, threads: usize) -> usize {
        match self.needed {
            None => 1,
            Some(needed) => {
                let schedule = self.schedule(threads);
                schedule
                    .lanes()
                    .div_ceil((needed / schedule.narrowest).max(1))
            }
        }
    }

    fn verify(
        &mut self,
        primes: &[u64],
        _: &(),
        candidates: &[&Candidate],
        executor: &Executor,
        statistics: &mut ModularStatistics,
    ) -> Result<Vec<Verification<()>>, ReductionError> {
        let count = self.checks();
        let mut unusable = vec![false; primes.len()];
        let jobs: Vec<Job<'a>> = primes
            .iter()
            .enumerate()
            .filter_map(|(owner, &prime)| {
                let field = Zp64::new(prime);
                let program = match self.compose.map(|program| program.reduce(&field)) {
                    None => None,
                    Some(Some(program)) => Some(Arc::new(program)),
                    Some(None) => {
                        unusable[owner] = true;
                        return None;
                    }
                };
                let mut rng = StdRng::seed_from_u64(
                    self.seed ^ VERIFICATION_POINTS_SALT ^ prime.rotate_left(29),
                );
                let mut used = HashSet::new();
                let mut points = Vec::with_capacity(count);
                while points.len() < count {
                    let value = rng.random_range(2..prime);
                    if used.insert(value) {
                        points.push(field.to_element(value));
                    }
                }
                Some(Job {
                    owner,
                    field,
                    points,
                    program,
                })
            })
            .collect();
        let slots = self.columns();
        let mut outcomes: Vec<Option<Verification<()>>> = unusable
            .iter()
            .map(|&unusable| unusable.then_some(Verification::Unusable))
            .collect();
        for (owner, points, batch) in self.replay(jobs, executor, statistics, None)? {
            let Some(batch) = batch else {
                outcomes[owner] = Some(Verification::Unusable);
                continue;
            };
            let field = Zp64::new(primes[owner]);
            let good: Vec<usize> = (0..points.len()).filter(|&j| batch.good[j]).collect();
            statistics.bad_points += points.len() - good.len();
            // Too few finite points, or the prime divides a lifted
            // denominator: draw another prime.
            let width = points.len();
            let scales = &self.scales;
            let checked =
                executor.map(candidates.iter().enumerate().collect(), |(t, candidate)| {
                    let (numerator, denominator) = candidate.reduce(&field)?;
                    // B3: a scaled candidate is `g = f K_int`.
                    let scale = match scales.get(t).and_then(Option::as_ref) {
                        Some(scale) => Some(scale.modulo(&field)?),
                        None => None,
                    };
                    Some(good.iter().all(|&j| {
                        let x = points[j];
                        let den = field::horner(&field, &denominator, x);
                        let mut value = batch.values[slots[t] * width + j];
                        if let Some(k) = &scale {
                            value = field.mul(&value, &field::horner(&field, k, x));
                        }
                        !field.is_zero(&den)
                            && field.mul(&value, &den) == field::horner(&field, &numerator, x)
                    }))
                })?;
            if good.len() < count || checked.iter().any(Option::is_none) {
                outcomes[owner] = Some(Verification::Unusable);
                continue;
            }
            outcomes[owner] = Some(Verification::Checked {
                disagreeing: checked
                    .iter()
                    .enumerate()
                    .filter(|(_, agrees)| **agrees == Some(false))
                    .map(|(t, _)| t)
                    .collect(),
            });
        }
        outcomes
            .into_iter()
            .map(|outcome| outcome.ok_or_else(|| error("a verification prime has no outcome")))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S1_PRIME: u64 = 4611686018427387847;

    fn s1_dense(f: &Zp64, coefficients: &[i64]) -> Poly {
        let mut poly: Poly = coefficients
            .iter()
            .map(|&c| KnownDenominator::root(f, c, 1))
            .collect();
        field::trim(f, &mut poly);
        poly
    }

    fn s1_product(f: &Zp64, roots: &[(i64, u64, usize)]) -> Poly {
        KnownDenominator {
            roots: roots.to_vec(),
            numerator_degree: 0,
        }
        .modulo(f)
    }

    /// `count` distinct seeded points away from the poles and the values of
    /// `numerator / denominator` there.
    fn s1_samples(
        f: &Zp64,
        numerator: &Poly,
        denominator: &Poly,
        count: usize,
    ) -> (Vec<Fe>, Vec<Fe>) {
        let mut rng = StdRng::seed_from_u64(17);
        let mut used = HashSet::new();
        let (mut xs, mut ys) = (vec![], vec![]);
        while xs.len() < count {
            let value = rng.random_range(2..f.get_prime());
            if !used.insert(value) {
                continue;
            }
            let x = f.to_element(value);
            let d = field::horner(f, denominator, x);
            if f.is_zero(&d) {
                continue;
            }
            xs.push(x);
            ys.push(f.div(&field::horner(f, numerator, x), &d));
        }
        (xs, ys)
    }

    fn s1_known(f: &Zp64, roots: &[(i64, u64, usize)], numerator_degree: usize) -> Interpolation {
        let known = KnownDenominator {
            roots: roots.to_vec(),
            numerator_degree,
        };
        Interpolation::Known {
            newton: Newton::new(),
            denominator: known.modulo(f),
            limit: numerator_degree + 1,
        }
    }

    const S1_ROOTS: [(i64, u64, usize); 4] = [(7, 2, 2), (-1, 1, 1), (3, 5, 1), (10, 3, 1)];

    /// The former RustRed Thiele (reciprocal differences over the prime,
    /// convergents updated by `a s + (x - c) b`, coprime monic result), the
    /// reference of the A/B test of the upstream interpolator.
    struct ReferenceThiele {
        nodes: Vec<Fe>,
        differences: Vec<Fe>,
        p_prev: Poly,
        q_prev: Poly,
        p: Poly,
        q: Poly,
        checks: usize,
    }

    impl ReferenceThiele {
        fn new(f: &Zp64) -> Self {
            Self {
                nodes: vec![],
                differences: vec![],
                p_prev: vec![f.one()],
                q_prev: vec![],
                p: vec![],
                q: vec![f.one()],
                checks: 0,
            }
        }

        /// `a * s + (x - c) * b`
        fn step(f: &Zp64, a: &Poly, s: Fe, c: Fe, b: &Poly) -> Poly {
            let mut result = vec![f.zero(); a.len().max(b.len() + 1)];
            for (index, coefficient) in a.iter().enumerate() {
                result[index] = f.mul(coefficient, &s);
            }
            for (index, coefficient) in b.iter().enumerate() {
                result[index + 1] = f.add(&result[index + 1], coefficient);
                result[index] = f.sub(&result[index], &f.mul(coefficient, &c));
            }
            field::trim(f, &mut result);
            result
        }

        /// One sample; the coprime monic result once `required` consecutive
        /// samples agree.
        fn push(&mut self, f: &Zp64, t: Fe, y: Fe, required: usize) -> Option<(Poly, Poly)> {
            if !self.nodes.is_empty() {
                let dv = field::horner(f, &self.q, t);
                if !f.is_zero(&dv) && f.mul(&y, &dv) == field::horner(f, &self.p, t) {
                    self.checks += 1;
                    return (self.checks >= required).then(|| self.reduced(f));
                }
            }
            self.checks = 0;
            let (mut numerator, mut denominator) = (y, f.one());
            for (x, a) in self.nodes.iter().zip(&self.differences) {
                let den = f.sub(&numerator, &f.mul(a, &denominator));
                if f.is_zero(&den) {
                    return None;
                }
                numerator = f.mul(&f.sub(&t, x), &denominator);
                denominator = den;
            }
            let b = f.div(&numerator, &denominator);
            if self.nodes.is_empty() {
                self.p = vec![b];
                field::trim(f, &mut self.p);
            } else {
                let c = *self.nodes.last().unwrap();
                let next_p = Self::step(f, &self.p, b, c, &self.p_prev);
                let next_q = Self::step(f, &self.q, b, c, &self.q_prev);
                self.p_prev = std::mem::replace(&mut self.p, next_p);
                self.q_prev = std::mem::replace(&mut self.q, next_q);
            }
            self.nodes.push(t);
            self.differences.push(b);
            None
        }

        fn reduced(&self, f: &Zp64) -> (Poly, Poly) {
            if self.p.is_empty() {
                return (vec![], vec![f.one()]);
            }
            let g = field::gcd(f, &self.p, &self.q);
            let (mut numerator, _) = field::quot_rem(f, &self.p, &g);
            let (mut denominator, _) = field::quot_rem(f, &self.q, &g);
            let lead = f.inv(denominator.last().unwrap());
            for c in numerator.iter_mut().chain(denominator.iter_mut()) {
                *c = f.mul(&*c, &lead);
            }
            field::trim(f, &mut numerator);
            (numerator, denominator)
        }
    }

    /// A/B of the upstream streaming interpolator against the former RustRed
    /// Thiele, fed one sample at a time (as a prime's batches arrive): on
    /// 6,000 random rational functions (numerator and denominator degrees
    /// 0..=12, a common factor of degree 0..=2, the zero function, constants)
    /// with 0..=3 required checks, both converge on the same sample, with the
    /// same node count (a later prime's need) and the same reduced image.
    #[test]
    fn upstream_thiele_takes_the_samples_nodes_and_image_of_the_former_one() {
        let f = Zp64::new(S1_PRIME);
        let mut rng = StdRng::seed_from_u64(0x7417);
        let random_poly = |degree: usize, rng: &mut StdRng| -> Poly {
            let mut poly: Poly = (0..=degree)
                .map(|_| f.to_element(rng.random_range(0..f.get_prime())))
                .collect();
            if let Some(last) = poly.last_mut()
                && f.is_zero(last)
            {
                *last = f.one();
            }
            poly
        };
        let mut converged_at = vec![];
        for case in 0..6_000usize {
            let required = case % 4;
            let (a, b, common) = (case / 4 % 13, case / 52 % 13, case / 676 % 3);
            let shared = random_poly(common, &mut rng);
            let mut numerator = if case % 97 == 0 {
                vec![]
            } else {
                random_poly(a, &mut rng)
            };
            let mut denominator = random_poly(b, &mut rng);
            numerator = poly_mul(&f, &numerator, &shared);
            denominator = poly_mul(&f, &denominator, &shared);
            field::trim(&f, &mut numerator);
            let (xs, ys) = s1_samples(&f, &numerator, &denominator, 2 * (a + b) + 12);
            let mut reference = ReferenceThiele::new(&f);
            let mut expected = None;
            for (index, (x, y)) in xs.iter().zip(&ys).enumerate() {
                if let Some(image) = reference.push(&f, *x, *y, required.max(1)) {
                    expected = Some((index + 1, reference.nodes.len(), image));
                    break;
                }
            }
            let (count, nodes, image) = expected.expect("the reference converges");
            let mut thiele = Thiele::new(&f);
            let mut got = None;
            for index in 1..=xs.len() {
                if thiele.feed(&f, &xs[..index], &ys[..index], required) {
                    got = Some((index, thiele.nodes, thiele.result.clone().unwrap()));
                    break;
                }
            }
            assert_eq!(got, Some((count, nodes, image)), "case {case}");
            // One batch of all the samples: the same image and nodes.
            let mut batch = Interpolation::Thiele(Thiele::new(&f));
            assert!(batch.feed(&f, &xs, &ys, required));
            assert_eq!(batch.nodes(), nodes, "case {case}");
            converged_at.push(count);
        }
        assert_eq!(converged_at.len(), 6_000);
    }

    /// S1: monic denominators split into their small rational roots (earlier
    /// roots first), and are refused with an irreducible factor or a root
    /// beyond the height.
    #[test]
    fn s1_denominators_split_into_small_rational_roots_or_are_refused() {
        let f = Zp64::new(S1_PRIME);
        let denominator = s1_product(&f, &S1_ROOTS);
        let mut seen = vec![];
        let mut roots = split_small_roots(&f, &denominator, &mut seen).expect("splits");
        assert_eq!(s1_product(&f, &roots), denominator);
        roots.sort();
        let mut expected = S1_ROOTS.to_vec();
        expected.sort();
        assert_eq!(roots, expected);
        assert_eq!(seen.len(), 4);
        // A later output reuses the roots found (no new ones).
        let again = split_small_roots(&f, &s1_product(&f, &[(-1, 1, 3), (7, 2, 1)]), &mut seen);
        assert_eq!(again, Some(vec![(-1, 1, 3), (7, 2, 1)]));
        assert_eq!(seen.len(), 4);
        // A constant denominator is kept with no roots.
        assert_eq!(
            split_small_roots(&f, &vec![f.one()], &mut seen),
            Some(vec![])
        );
        // (x^2 - 2)(x - 1) and x - 65: refused.
        let quadratic = times_linear(&f, &s1_dense(&f, &[-2, 0, 1]), f.one());
        assert_eq!(split_small_roots(&f, &quadratic, &mut seen), None);
        assert_eq!(
            split_small_roots(&f, &s1_product(&f, &[(65, 1, 1)]), &mut seen),
            None
        );
        assert_eq!(KnownMode::parse(None), Ok(KnownMode::Off));
        assert_eq!(KnownMode::parse(Some("0")), Ok(KnownMode::Off));
        assert_eq!(KnownMode::parse(Some("1")), Ok(KnownMode::On));
        assert_eq!(KnownMode::parse(Some("mutate")), Ok(KnownMode::Mutate));
        assert!(KnownMode::parse(Some("on")).is_err());
    }

    /// S1: with the right denominator the numerator alone is interpolated
    /// (degree + 1 nodes + the checks) and the image is Thiele's; a zero
    /// output and a numerator sharing a factor with the kept denominator (an
    /// unlucky prime) give Thiele's reduced image too.
    #[test]
    fn s1_a_kept_denominator_gives_the_thiele_image_with_fewer_points() {
        let f = Zp64::new(S1_PRIME);
        let checks = 2;
        let numerator = s1_dense(&f, &[5, -3, 0, 11, 1, -7, 2]);
        let denominator = s1_product(&f, &S1_ROOTS);
        let (xs, ys) = s1_samples(&f, &numerator, &denominator, 40);
        let mut thiele = Interpolation::Thiele(Thiele::new(&f));
        assert!(thiele.feed(&f, &xs, &ys, checks));
        assert_eq!(thiele.nodes(), 6 + 5 + 1);
        let reference = thiele.result(&f).expect("converged");
        let mut known = s1_known(&f, &S1_ROOTS, 6);
        // Exactly 7 nodes and 2 checks: converged on 9 points.
        assert!(known.feed(&f, &xs[..9], &ys[..9], checks));
        assert_eq!(known.nodes(), 7);
        assert_eq!(known.result(&f), Some(reference.clone()));
        // Zero.
        let zero = vec![f.zero(); 20];
        let mut known = s1_known(&f, &[], 0);
        assert!(known.feed(&f, &xs[..20], &zero, checks));
        let mut thiele = Interpolation::Thiele(Thiele::new(&f));
        assert!(thiele.feed(&f, &xs[..20], &zero, checks));
        assert_eq!(known.result(&f), thiele.result(&f));
        assert_eq!(known.result(&f), Some((vec![], vec![f.one()])));
        // N = (x - 2) M over D = (x - 2) E: the reduced image M / E.
        let shared = times_linear(&f, &numerator, f.to_element(2));
        let roots = [(2, 1, 1), (-1, 1, 1), (3, 5, 1)];
        let (xs, ys) = s1_samples(&f, &shared, &s1_product(&f, &roots), 40);
        let mut thiele = Interpolation::Thiele(Thiele::new(&f));
        assert!(thiele.feed(&f, &xs, &ys, checks));
        let mut known = s1_known(&f, &roots, 7);
        assert!(known.feed(&f, &xs, &ys, checks));
        assert!(matches!(known, Interpolation::Known { .. }));
        assert_eq!(known.result(&f), thiele.result(&f));
        assert_eq!(known.result(&f).unwrap().1.len(), 3);
    }

    /// S1 mutation test: a wrong kept denominator (a root moved, an extra
    /// factor, a numerator degree too low) is refuted by the check points
    /// within the S1 budget (numerator degree + 1 + checks points), the output
    /// falls back to Thiele on all its points, and the image is Thiele's.
    #[test]
    fn s1_the_check_points_refute_a_wrong_denominator() {
        let f = Zp64::new(S1_PRIME);
        let checks = 2;
        let numerator = s1_dense(&f, &[5, -3, 0, 11, 1, -7, 2]);
        let denominator = s1_product(&f, &S1_ROOTS);
        let (xs, ys) = s1_samples(&f, &numerator, &denominator, 40);
        let mut thiele = Interpolation::Thiele(Thiele::new(&f));
        assert!(thiele.feed(&f, &xs, &ys, checks));
        let reference = thiele.result(&f).expect("converged");
        let moved = [(9, 2, 2), (-1, 1, 1), (3, 5, 1), (10, 3, 1)];
        let extra = [(7, 2, 2), (-1, 1, 1), (3, 5, 1), (10, 3, 1), (1, 1, 1)];
        for (roots, degree) in [(&moved[..], 6), (&extra[..], 6), (&S1_ROOTS[..], 5)] {
            let mut state = s1_known(&f, roots, degree);
            // The S1 budget does not converge and already refutes.
            assert!(!state.feed(
                &f,
                &xs[..degree + 1 + checks],
                &ys[..degree + 1 + checks],
                checks
            ));
            assert!(
                matches!(state, Interpolation::FellBack(_)),
                "{roots:?} {degree}: not refuted within the S1 budget"
            );
            // Topped up, Thiele converges to the reference image.
            assert!(state.feed(&f, &xs, &ys, checks));
            assert_eq!(
                state.result(&f),
                Some(reference.clone()),
                "{roots:?} {degree}"
            );
        }
    }


    /// T3: `numerator` as frozen rationals at `degrees` (others unfrozen).
    fn t3_values(numerator: &[i64], frozen: &[usize]) -> Vec<Option<Rational>> {
        numerator
            .iter()
            .enumerate()
            .map(|(k, &c)| frozen.contains(&k).then(|| Rational::from(c)))
            .collect()
    }

    fn t3_frozen(f: &Zp64, values: &[Option<Rational>], mutate: bool) -> Interpolation {
        let known = KnownDenominator {
            roots: S1_ROOTS.to_vec(),
            numerator_degree: values.len() - 1,
        };
        Interpolation::Frozen {
            solve: FrozenSolve::new(f, values, mutate).expect("some value frozen"),
            denominator: known.modulo(f),
            limit: values.len(),
        }
    }

    /// T3: `RUSTRED_SAMPLED_FREEZE_COEFFS` values, and the refusal without S1.
    /// T3c: Yun's square-free decomposition over the prime gives `s_j` with
    /// `r = prod_j s_j^j`, and `PendingRest` lifts the parts of a known `R`
    /// from images whose denominators carry the small roots too (the margin
    /// accepts the small parts after one prime, a part with a 150-bit
    /// coefficient only after enough primes; a wrong multiplicity pattern or a
    /// missing small root is not absorbed).
    #[test]
    fn t3c_square_free_parts_are_lifted_over_q() {
        let f = Zp64::new(super::super::lift::first_primes(1, false, 1)[0]);
        let c = |v: i64| {
            let e = f.to_element(v.unsigned_abs());
            if v < 0 { f.neg(&e) } else { e }
        };
        let s1: Poly = vec![c(7), c(1), c(1)]; // x^2 + x + 7
        let s2: Poly = vec![c(5), c(-3), c(1)]; // x^2 - 3x + 5
        let s3: Poly = vec![c(11), c(1)]; // x + 11
        let mut r = s1.clone();
        for _ in 0..2 {
            r = poly_mul(&f, &r, &s2);
        }
        for _ in 0..3 {
            r = poly_mul(&f, &r, &s3);
        }
        assert_eq!(square_free(&f, &r), vec![(1, s1.clone()), (2, s2.clone()), (3, s3.clone())]);
        assert_eq!(square_free(&f, &s1), vec![(1, s1.clone())]);
        // The kept roots (x - 2)^2 (x + 1/3) times R; numerator degree 4.
        let roots = vec![(2, 1, 2), (-1, 3, 1)];
        let known = KnownDenominator { roots: roots.clone(), numerator_degree: 4 };
        let denominator = poly_mul(&f, &known.modulo(&f), &r);
        let numerator: Poly = vec![c(1), c(2), c(3), c(4), c(5)];
        let mut pending = PendingRest::new(&f, roots.clone(), 4, &r);
        assert_eq!(pending.rest_degree(), 2 + 4 + 3);
        let parts = pending.reconstruct().expect("small parts from one prime");
        let rational = |v: i64| Rational::from(v);
        assert_eq!(
            parts,
            vec![
                (1, vec![rational(7), rational(1)]),
                (2, vec![rational(5), rational(-3)]),
                (3, vec![rational(11)]),
            ]
        );
        assert_eq!(
            pending.rest_of(&f, &numerator, &denominator),
            Ok(vec![vec![7, 1], vec![5, f.get_prime() - 3], vec![11]])
        );
        // Another pattern (s2 once more) or a missing root: not absorbed.
        let other = poly_mul(&f, &denominator, &s2);
        assert_eq!(
            pending.rest_of(&f, &numerator, &other),
            Err(RestRefusal::Pattern)
        );
        let (without, _) = field::quot_rem(&f, &denominator, &vec![f.neg(&c(2)), c(1)]);
        let without = poly_mul(&f, &without, &vec![c(9), c(1)]);
        assert_eq!(
            pending.rest_of(&f, &numerator, &without),
            Err(RestRefusal::Pattern)
        );
        // A part with a large coefficient needs several primes.
        let big = Integer::from(3u64).pow(95) + Integer::from(7u64);
        let primes = super::super::lift::first_primes(1, false, 4);
        let mut lifted = None;
        let mut first: Option<PendingRest> = None;
        for (k, &prime) in primes.iter().enumerate() {
            let g = Zp64::new(prime);
            let part: Poly = vec![field::reduce(&g, &big), g.one()]; // x + big
            let rest = poly_mul(&g, &part, &part); // (x + big)^2
            let lower = square_free(&g, &rest)[0].1[0];
            match first.as_mut() {
                None => {
                    let p = PendingRest::new(&g, vec![], 0, &rest);
                    assert_eq!(p.parts[0].0, 2);
                    lifted = p.reconstruct();
                    first = Some(p);
                }
                Some(p) => lifted = p.absorb(prime, &[vec![field::to_u64(&g, &lower)]]),
            }
            if lifted.is_some() {
                assert!(k >= 2, "a 151-bit coefficient within the margin after {} primes", k + 1);
                break;
            }
        }
        assert_eq!(lifted, Some(vec![(2, vec![Rational::from(big)])]));
    }

    /// A dense polynomial over Q modulo `f` (test helper).
    fn b1_reduce(f: &Zp64, poly: &[Rational]) -> Poly {
        reduce_rational_poly(f, poly).expect("no denominator divisible by the prime")
    }

    /// sym-5a9c-b4b5 (Symbolica 7c2d58a22's recombination): an irreducible
    /// quartic over Q splitting into four linear factors modulo the first
    /// prime (the minimal polynomial of `sqrt(a) + sqrt(b)`: `a`, `b` and `ab`
    /// no squares, `a` and `b` squares modulo the prime; no pair or triple of
    /// its modular factors lifts) is learned as one four-factor product; the
    /// large factor beside it is left to the CRT.
    #[test]
    fn b1_a_quartic_split_into_four_modular_factors_is_recombined() {
        let primes = super::super::lift::first_primes(1, false, 4);
        let f = Zp64::new(primes[0]);
        let q = |v: i64| Rational::from(v);
        let half = (f.get_prime() - 1) / 2;
        let square = |v: i64| ((v as f64).sqrt() as i64).pow(2) == v;
        let residues: Vec<i64> = (2..200i64)
            .filter(|&v| !square(v) && f.is_one(&f.pow(&f.to_element(v as u64), half)))
            .collect();
        let a = residues[0];
        let b = *residues[1..].iter().find(|&&b| !square(a * b)).expect("a second residue");
        // x^4 - 2 (a + b) x^2 + (a - b)^2
        let quartic = vec![q((a - b) * (a - b)), q(0), q(-2 * (a + b)), q(0), q(1)];
        let big = Integer::from(2u64).pow(70) + Integer::from(11u64);
        let x_big = vec![Rational::from(big), q(1)];
        let part = b1_reduce(&f, &q_mul(&quartic, &x_big));
        let (k, quotient) = small_factors(&f, &part);
        assert_eq!(k, quartic, "the quartic (a = {a}, b = {b}) recombined from four factors");
        assert_eq!(quotient, b1_reduce(&f, &x_big));
    }

    /// Option B (B1): the small irreducible factors of a non-split part are
    /// learned from the first prime, alone or recombined (an irreducible
    /// `x^2 - a` that splits modulo the prime); a large factor is left to the
    /// CRT, which then lifts only the quotient; the lifted parts are the
    /// whole `s_j`. A learned product that does not divide a later prime's
    /// part refuses that image (`Factor`), and `mutate` makes every learned
    /// product wrong.
    #[test]
    fn b1_small_denominator_factors_are_learned_from_the_first_prime() {
        let primes = super::super::lift::first_primes(1, false, 4);
        let f = Zp64::new(primes[0]);
        let q = |v: i64| Rational::from(v);
        // An `a` that is no square over Q but one modulo the first prime.
        let half = (f.get_prime() - 1) / 2;
        let a = (2..200i64)
            .filter(|a| ((*a as f64).sqrt() as i64).pow(2) != *a)
            .find(|a| f.is_one(&f.pow(&f.to_element(*a as u64), half)))
            .expect("a quadratic residue");
        let x2_a = vec![q(-a), q(0), q(1)]; // x^2 - a: two large modular roots
        let x2_x_7 = vec![q(7), q(1), q(1)]; // x^2 + x + 7
        let big = Integer::from(2u64).pow(70) + Integer::from(11u64);
        let x_big = vec![Rational::from(big.clone()), q(1)]; // x + 2^70 + 11
        let x2_3 = vec![q(3), q(0), q(1)]; // x^2 + 3, squared
        let first = q_mul(&q_mul(&x2_x_7, &x2_a), &x_big);
        let rest_over_q = q_mul(&first, &q_mul(&x2_3, &x2_3));
        // The split modulo the first prime.
        let part = b1_reduce(&f, &first);
        let (k, quotient) = small_factors(&f, &part);
        assert_eq!(
            k,
            q_mul(&x2_x_7, &x2_a),
            "the small factors, x^2 - {a} recombined"
        );
        assert_eq!(quotient, b1_reduce(&f, &x_big));
        // The parts: s_1 = (x^2 + x + 7)(x^2 - a)(x + big) with K_1 the first
        // two, s_2 = x^2 + 3 known at once.
        let pending = PendingRest::new_factored(
            &f,
            vec![],
            0,
            &b1_reduce(&f, &rest_over_q),
            FactorRestMode::On,
        );
        assert_eq!(pending.known, vec![k.clone(), x2_3.clone()]);
        assert_eq!(pending.rest_degree(), 5 + 2 * 2);
        assert_eq!(pending.learned(), (true, false));
        assert_eq!(
            pending.reconstruct(),
            None,
            "a 71-bit coefficient is not within the margin"
        );
        // Later primes: divided by K_1, the quotient's coefficient lifted.
        let mut lifted = None;
        let mut absorbing = pending;
        for &prime in &primes[1..] {
            let g = Zp64::new(prime);
            let rest = absorbing
                .rest_of(&g, &vec![g.one()], &b1_reduce(&g, &rest_over_q))
                .expect("K_1 divides its part");
            assert_eq!(
                rest,
                vec![vec![field::to_u64(&g, &field::reduce(&g, &big))], vec![]]
            );
            lifted = absorbing.absorb(prime, &rest);
            if lifted.is_some() {
                break;
            }
        }
        let lower = |poly: &[Rational]| poly[..poly.len() - 1].to_vec();
        assert_eq!(lifted, Some(vec![(1, lower(&first)), (2, lower(&x2_3))]));
        // A part that K_1 does not divide: refused as a factor, not as a
        // pattern; a wrong pattern stays a pattern.
        let g = Zp64::new(primes[1]);
        let pending = PendingRest::new_factored(
            &f,
            vec![],
            0,
            &b1_reduce(&f, &rest_over_q),
            FactorRestMode::On,
        );
        let other = q_mul(
            &q_mul(&q_mul(&x2_x_7, &vec![q(-a - 1), q(0), q(1)]), &x_big),
            &q_mul(&x2_3, &x2_3),
        );
        assert_eq!(
            pending.rest_of(&g, &vec![g.one()], &b1_reduce(&g, &other)),
            Err(RestRefusal::Factor)
        );
        assert_eq!(
            pending.rest_of(&g, &vec![g.one(), g.one()], &b1_reduce(&g, &rest_over_q)),
            Err(RestRefusal::Pattern)
        );
        // mutate: every learned product moved, so the true part is refused.
        let mutated = PendingRest::new_factored(
            &f,
            vec![],
            0,
            &b1_reduce(&f, &rest_over_q),
            FactorRestMode::Mutate,
        );
        assert_ne!(mutated.known[0], k);
        assert_ne!(mutated.known[1], x2_3);
        assert_eq!(
            mutated.rest_of(&g, &vec![g.one()], &b1_reduce(&g, &rest_over_q)),
            Err(RestRefusal::Factor)
        );
        // Off: nothing learned, the whole parts lift (as T3c).
        let plain = PendingRest::new_factored(
            &f,
            vec![],
            0,
            &b1_reduce(&f, &rest_over_q),
            FactorRestMode::Off,
        );
        assert_eq!(plain.learned(), (false, false));
        assert_eq!(plain.known, vec![vec![q(1)], vec![q(1)]]);
    }

    /// Option B (B2): the known part of a pending rest at a later prime is
    /// S1's roots times every learned `K_j^j`, and the part still lifting
    /// has the rest's other degree.
    #[test]
    fn b2_the_known_part_of_a_pending_rest_is_the_roots_and_the_learned_factors() {
        let primes = super::super::lift::first_primes(1, false, 2);
        let (f, g) = (Zp64::new(primes[0]), Zp64::new(primes[1]));
        let q = |v: i64| Rational::from(v);
        let x2_x_7 = vec![q(7), q(1), q(1)];
        let big = Integer::from(2u64).pow(70) + Integer::from(11u64);
        let x_big = vec![Rational::from(big), q(1)];
        // s_1 = (x^2 + x + 7)(x + big), s_2 = x^2 + 3 + big x.
        let s2 = vec![q(3), Rational::from(Integer::from(2u64).pow(66) + 5), q(1)];
        let rest = q_mul(&q_mul(&x2_x_7, &x_big), &q_mul(&s2, &s2));
        let roots = vec![(7, 2, 2), (-1, 1, 1)];
        let pending = PendingRest::new_factored(
            &f,
            roots.clone(),
            6,
            &b1_reduce(&f, &rest),
            FactorRestMode::On,
        );
        assert_eq!(pending.learned(), (true, false));
        assert_eq!(pending.unknown_degree(), 1 + 2 * 2);
        // K = the roots (degree 3) times x^2 + x + 7.
        let expected = poly_mul(&g, &s1_product(&g, &roots), &b1_reduce(&g, &x2_x_7));
        assert_eq!(
            expected.len() - 1 + pending.unknown_degree(),
            pending.roots_degree() + pending.rest_degree()
        );
        assert_eq!(pending.known_modulo(&g), Some(expected));
        // Nothing learned: K is the roots alone.
        let plain = PendingRest::new_factored(
            &f,
            roots.clone(),
            6,
            &b1_reduce(&f, &rest),
            FactorRestMode::Off,
        );
        assert_eq!(plain.unknown_degree(), 3 + 2 * 2);
        assert_eq!(plain.known_modulo(&g), Some(s1_product(&g, &roots)));
    }

    /// Option B (B2): with the first prime's degree bounds `(n, m')`
    /// prescribed, `value x K` converges on `n + m' + 1` points plus the
    /// checks to Thiele's image (Thiele needs `max(2n, 2m + 1)` nodes, `m =
    /// deg K + m'`); a wrong `K` (moved by one, as `mutate`) or a bound too
    /// small is refuted within that budget, and the output then falls back
    /// to Thiele's image on all its points.
    #[test]
    fn b2_prescribed_degrees_give_the_thiele_image_on_n_plus_m_prime_plus_one_points() {
        let f = Zp64::new(S1_PRIME);
        let checks = 2;
        let mut rng = StdRng::seed_from_u64(29);
        let mut random = |degree: usize, monic: bool| -> Poly {
            let mut poly: Poly = (0..=degree)
                .map(|_| f.to_element(rng.random_range(0..f.get_prime())))
                .collect();
            if monic {
                poly[degree] = f.one();
            } else if f.is_zero(&poly[degree]) {
                poly[degree] = f.one();
            }
            poly
        };
        let partial = |known: &Poly, n: usize, m: usize| Interpolation::Partial {
            solve: Cauchy::new(&f, n, m),
            known: known.clone(),
            limit: n + m + 1,
        };
        let (mut thiele_nodes, mut partial_nodes) = (0, 0);
        for case in 0..450 {
            let n = case % 9;
            let known_degree = 1 + case / 9 % 5;
            let m = case / 45 % 5;
            let numerator = random(n, false);
            let known = random(known_degree, true);
            let unknown = random(m, true);
            let denominator = poly_mul(&f, &known, &unknown);
            let (xs, ys) = s1_samples(&f, &numerator, &denominator, 60);
            let mut thiele = Interpolation::Thiele(Thiele::new(&f));
            assert!(thiele.feed(&f, &xs, &ys, checks), "case {case}");
            let reference = thiele.result(&f).expect("converged");
            assert_eq!(
                reference.1.len(),
                known_degree + m + 1,
                "case {case}: coprime"
            );
            let budget = n + m + 1 + checks;
            let mut state = partial(&known, n, m);
            assert!(
                state.feed(&f, &xs[..budget], &ys[..budget], checks),
                "case {case}"
            );
            assert_eq!(state.nodes(), n + m + 1, "case {case}");
            assert_eq!(state.result(&f), Some(reference.clone()), "case {case}");
            assert_eq!(
                thiele.nodes(),
                (2 * n).max(2 * (known_degree + m) + 1),
                "case {case}"
            );
            thiele_nodes += thiele.nodes();
            partial_nodes += state.nodes();
            // Thiele on value x K needs max(2n, 2m' + 1) nodes.
            let scaled: Vec<Fe> = xs
                .iter()
                .zip(&ys)
                .map(|(x, y)| f.mul(y, &field::horner(&f, &known, *x)))
                .collect();
            let mut on_scaled = Interpolation::Thiele(Thiele::new(&f));
            assert!(on_scaled.feed(&f, &xs, &scaled, checks), "case {case}");
            assert_eq!(on_scaled.nodes(), (2 * n).max(2 * m + 1), "case {case}");
            // Refuted within the budget, then Thiele's image.
            let mut moved = known.clone();
            moved[0] = f.add(&moved[0], &f.one());
            let mut wrong = vec![(moved, n, m)];
            if n > 0 {
                wrong.push((known.clone(), n - 1, m));
            }
            if m > 0 {
                wrong.push((known.clone(), n, m - 1));
            }
            for (k, n_bound, m_bound) in wrong {
                let mut state = partial(&k, n_bound, m_bound);
                let budget = n_bound + m_bound + 1 + checks;
                assert!(
                    !state.feed(&f, &xs[..budget], &ys[..budget], checks),
                    "case {case}"
                );
                assert!(
                    matches!(state, Interpolation::FellBack(_)),
                    "case {case} ({n_bound}, {m_bound}): not refuted within the budget"
                );
                assert!(state.feed(&f, &xs, &ys, checks), "case {case}");
                assert_eq!(state.result(&f), Some(reference.clone()), "case {case}");
            }
        }
        eprintln!(
            "b2: Thiele {thiele_nodes} nodes, prescribed degrees {partial_nodes} points (450 cases)"
        );
        assert!(partial_nodes < thiele_nodes);
        // Zero: 0 / 1 on n + m + 1 points.
        let known = vec![f.one(), f.one()];
        let xs: Vec<Fe> = (2..12).map(|v| f.to_element(v)).collect();
        let zero = vec![f.zero(); xs.len()];
        let mut state = partial(&known, 3, 2);
        assert!(state.feed(&f, &xs[..8], &zero[..8], checks));
        assert_eq!(state.result(&f), Some((vec![], vec![f.one()])));
    }

    /// Option B (B3): the normalization is the primitive integer multiple of
    /// the monic known part (positive leading coefficient), unusable at a
    /// prime dividing its leading coefficient, and the lift's frozen values
    /// of `g = f K_int` give `f`'s (a partly frozen denominator: none of
    /// `f`'s).
    #[test]
    fn b3_the_scale_is_primitive_and_frozen_values_return_to_f() {
        let q = |a: i64, b: i64| &Rational::from(a) / &Rational::from(b);
        let int = |values: &[i64]| values.iter().map(|&v| Integer::from(v)).collect::<Vec<_>>();
        // K = (x - 3/2)(x + 1/5) = x^2 - 13/10 x - 3/10: K_int = 10 x^2 - 13 x - 3.
        let known = KnownDenominator {
            roots: vec![(3, 2, 1), (-1, 5, 1)],
            numerator_degree: 0,
        };
        let monic = known.over_q();
        assert_eq!(monic, vec![q(-3, 10), q(-13, 10), q(1, 1)]);
        let scale = Scale::of(&monic).expect("positive degree");
        assert_eq!(scale.k, int(&[-3, -13, 10]));
        assert_eq!(
            (scale.monic(), scale.degree(), scale.lead()),
            (monic.clone(), 2, q(10, 1))
        );
        assert_eq!(Scale::of(&[q(1, 1)]), None);
        assert_eq!(
            Scale::of(&[q(1, 2), q(1, 1)]).map(|s| s.k),
            Some(int(&[1, 2]))
        );
        assert_eq!(
            Scale::of(&[q(4, 1), q(1, 1)]).map(|s| s.k),
            Some(int(&[4, 1]))
        );
        // modulo: unusable where the prime divides 10.
        assert_eq!(scale.modulo(&Zp64::new(5)), None);
        let f = Zp64::new(S1_PRIME);
        assert_eq!(
            scale
                .modulo(&f)
                .map(|k| poly_mul(&f, &k, &vec![f.inv(&f.to_element(10))])),
            Some(known.modulo(&f))
        );
        // f = (3 x - 1) / (K (x - 7)); g = f K_int = 10 (3 x - 1) / (x - 7).
        let values = vec![Some(q(-10, 1)), Some(q(30, 1)), Some(q(-7, 1))];
        let (degrees, unscaled) = unscale_frozen(
            &scale,
            &Frozen {
                degrees: Some((1, 1)),
                values: &values,
                reused: 0,
                taylor: None,
            },
        );
        assert_eq!(degrees, Some((1, 3)));
        let denominator = q_mul(&monic, &[q(-7, 1), q(1, 1)]);
        let mut expected = vec![Some(q(-1, 1)), Some(q(3, 1))];
        expected.extend(denominator[..3].iter().cloned().map(Some));
        assert_eq!(unscaled, expected);
        let values = vec![None, Some(q(30, 1)), None];
        let (_, unscaled) = unscale_frozen(
            &scale,
            &Frozen {
                degrees: Some((1, 1)),
                values: &values,
                reused: 0,
                taylor: None,
            },
        );
        assert_eq!(unscaled, vec![None, Some(q(3, 1)), None, None, None]);
        let (degrees, unscaled) = unscale_frozen(
            &scale,
            &Frozen {
                degrees: None,
                values: &[],
                reused: 0,
                taylor: None,
            },
        );
        assert_eq!((degrees, unscaled), (None, vec![]));
    }

    /// Option B: `RUSTRED_SAMPLED_FACTOR_REST` is `0`, `1` or `mutate`, and
    /// refused without T3 and S1.
    #[test]
    fn b_factor_rest_values_and_the_freeze_requirement() {
        assert_eq!(FactorRestMode::parse(None), Ok(FactorRestMode::Off));
        assert_eq!(FactorRestMode::parse(Some("")), Ok(FactorRestMode::Off));
        assert_eq!(FactorRestMode::parse(Some("0")), Ok(FactorRestMode::Off));
        assert_eq!(FactorRestMode::parse(Some("1")), Ok(FactorRestMode::On));
        assert_eq!(
            FactorRestMode::parse(Some("mutate")),
            Ok(FactorRestMode::Mutate)
        );
        for bad in ["on", "2", " 1", "true"] {
            assert!(FactorRestMode::parse(Some(bad)).is_err(), "{bad}");
        }
        let on = Ok(FactorRestMode::On);
        let freeze = Ok(FreezeMode::On);
        let known = Ok(KnownMode::On);
        assert_eq!(FactorRestMode::with_freeze(on.clone(), &freeze, &known), on);
        assert_eq!(
            FactorRestMode::with_freeze(
                Ok(FactorRestMode::Mutate),
                &Ok(FreezeMode::Mutate),
                &Ok(KnownMode::Mutate)
            ),
            Ok(FactorRestMode::Mutate)
        );
        assert_eq!(
            FactorRestMode::with_freeze(
                Ok(FactorRestMode::Off),
                &Ok(FreezeMode::Off),
                &Ok(KnownMode::Off)
            ),
            Ok(FactorRestMode::Off)
        );
        for (freeze, known) in [
            (Ok(FreezeMode::Off), Ok(KnownMode::On)),
            (Ok(FreezeMode::On), Ok(KnownMode::Off)),
            (Err("bad".to_owned()), Ok(KnownMode::On)),
        ] {
            let refused = FactorRestMode::with_freeze(on.clone(), &freeze, &known).unwrap_err();
            assert!(
                refused.starts_with("RUSTRED_SAMPLED_FACTOR_REST needs"),
                "{refused}"
            );
        }
        assert!(FactorRestMode::with_freeze(Err("x".to_owned()), &freeze, &known).is_err());
    }

    #[test]
    fn t3_freeze_values_and_the_s1_requirement() {
        assert_eq!(FreezeMode::parse(None), Ok(FreezeMode::Off));
        assert_eq!(FreezeMode::parse(Some("0")), Ok(FreezeMode::Off));
        assert_eq!(FreezeMode::parse(Some("1")), Ok(FreezeMode::On));
        assert_eq!(FreezeMode::parse(Some("mutate")), Ok(FreezeMode::Mutate));
        assert!(FreezeMode::parse(Some("on")).is_err());
        let off = Ok(KnownMode::Off);
        let on = Ok(KnownMode::On);
        assert_eq!(FreezeMode::with_known(Ok(FreezeMode::Off), &off), Ok(FreezeMode::Off));
        assert_eq!(FreezeMode::with_known(Ok(FreezeMode::On), &on), Ok(FreezeMode::On));
        assert!(
            FreezeMode::with_known(Ok(FreezeMode::On), &off)
                .unwrap_err()
                .contains("needs RUSTRED_SAMPLED_KNOWN_DENOMINATOR=1")
        );
        assert!(FreezeMode::with_known(Ok(FreezeMode::Mutate), &off).is_err());
    }

    /// T3: with frozen numerator coefficients only the others are solved:
    /// U unfrozen coefficients take U points plus the checks (all frozen: the
    /// checks alone), and the image is S1's and Thiele's.
    #[test]
    fn t3_frozen_coefficients_give_the_s1_image_with_fewer_points() {
        let f = Zp64::new(S1_PRIME);
        let checks = 2;
        const N: [i64; 7] = [5, -3, 0, 11, 1, -7, 2];
        let numerator = s1_dense(&f, &N);
        let denominator = s1_product(&f, &S1_ROOTS);
        let (xs, ys) = s1_samples(&f, &numerator, &denominator, 40);
        let mut thiele = Interpolation::Thiele(Thiele::new(&f));
        assert!(thiele.feed(&f, &xs, &ys, checks));
        let reference = thiele.result(&f).expect("converged");
        for frozen in [
            vec![0, 1, 2, 5, 6],
            vec![3],
            vec![0, 6],
            vec![1, 2, 3, 4, 5, 6],
            (0..7).collect::<Vec<_>>(),
        ] {
            let values = t3_values(&N, &frozen);
            let unknown = 7 - frozen.len();
            let mut state = t3_frozen(&f, &values, false);
            // one point short: not done
            if unknown + checks > 1 {
                assert!(!state.feed(&f, &xs[..unknown + checks - 1], &ys[..unknown + checks - 1], checks));
            }
            assert!(
                state.feed(&f, &xs[..unknown + checks], &ys[..unknown + checks], checks),
                "{frozen:?}"
            );
            assert!(matches!(state, Interpolation::Frozen { .. }), "{frozen:?}");
            assert_eq!(state.nodes(), unknown, "{frozen:?}");
            assert_eq!(state.result(&f), Some(reference.clone()), "{frozen:?}");
        }
        // the solver alone: x^1 + 3 x^4 at three points
        let rows: Vec<(Fe, Fe)> = [2u64, 3, 5]
            .iter()
            .map(|&x| {
                let x = f.to_element(x);
                let x4 = f.mul(&f.mul(&x, &x), &f.mul(&x, &x));
                (x, f.add(&x, &f.mul(&f.to_element(3), &x4)))
            })
            .collect();
        assert_eq!(
            solve_powers(&f, &rows, &[0, 1, 4]),
            Some(vec![f.zero(), f.one(), f.to_element(3)])
        );
        // a singular system (the same point twice) is refused
        let twice = [rows[0], rows[0]];
        assert_eq!(solve_powers(&f, &twice, &[0, 1]), None);
    }

    /// T3 mutation test: a wrong frozen value (moved by one: `mutate`, or
    /// replaced) is refuted by the check points within U + checks points, the
    /// output falls back to S1's Newton on all its points and, topped up,
    /// gives the reference image. A wrong frozen value under a wrong kept
    /// denominator falls back twice (to Thiele).
    #[test]
    fn t3_the_check_points_refute_a_wrong_frozen_value() {
        let f = Zp64::new(S1_PRIME);
        let checks = 2;
        const N: [i64; 7] = [5, -3, 0, 11, 1, -7, 2];
        let numerator = s1_dense(&f, &N);
        let denominator = s1_product(&f, &S1_ROOTS);
        let (xs, ys) = s1_samples(&f, &numerator, &denominator, 40);
        let mut thiele = Interpolation::Thiele(Thiele::new(&f));
        assert!(thiele.feed(&f, &xs, &ys, checks));
        let reference = thiele.result(&f).expect("converged");
        let mut refuted = 0;
        for frozen in [vec![0, 1, 2, 5, 6], vec![3], (0..7).collect::<Vec<_>>()] {
            let unknown = 7 - frozen.len();
            let mut wrong = t3_values(&N, &frozen);
            let k = frozen[frozen.len() / 2];
            wrong[k] = Some(Rational::from((123457, 11)));
            for (values, mutate) in [(t3_values(&N, &frozen), true), (wrong, false)] {
                let mut state = t3_frozen(&f, &values, mutate);
                // U + checks points: refuted (not done), now S1's Newton
                let done = state.feed(&f, &xs[..unknown + checks], &ys[..unknown + checks], checks);
                assert!(!done, "{frozen:?} {mutate}");
                assert!(
                    matches!(state, Interpolation::Known { .. }),
                    "{frozen:?} {mutate}: refuted to S1"
                );
                refuted += 1;
                assert!(state.feed(&f, &xs, &ys, checks));
                assert_eq!(state.result(&f), Some(reference.clone()), "{frozen:?} {mutate}");
            }
        }
        assert_eq!(refuted, 6);
        // a wrong frozen value over a wrong kept denominator: Thiele at last
        let moved = [(9, 2, 2), (-1, 1, 1), (3, 5, 1), (10, 3, 1)];
        let known = KnownDenominator {
            roots: moved.to_vec(),
            numerator_degree: 6,
        };
        let mut state = Interpolation::Frozen {
            solve: FrozenSolve::new(&f, &t3_values(&N, &[0, 1]), true).unwrap(),
            denominator: known.modulo(&f),
            limit: 7,
        };
        assert!(state.feed(&f, &xs, &ys, checks));
        assert!(matches!(state, Interpolation::FellBack(_)));
        assert_eq!(state.result(&f), Some(reference));
    }

    fn store_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rr-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn one_batch(field: &Zp64) -> (Vec<Fe>, ReplayBatch) {
        let points: Vec<Fe> = (3..7).map(|x| field.to_element(x)).collect();
        let values = (0..2 * points.len())
            .map(|v| field.to_element(v as u64 + 11))
            .collect();
        let batch = ReplayBatch {
            values,
            good: vec![true; points.len()],
            cancel_checks: 0,
        };
        (points, batch)
    }

    /// Third gate (a): ENOSPC on the store's write is a loud error naming the
    /// file (the store is `/dev/full`).
    #[test]
    fn a_full_disk_stops_the_store_loudly() {
        let _serial = super::super::super::resume::STORAGE_STOP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = super::super::super::resume::take_storage_stop();
        let dir = store_dir("enospc");
        let mut store = PointStore::open(&dir, [7; 32], None).unwrap();
        // Writes to /dev/full fail with ENOSPC (opened only for the append:
        // reading it never ends).
        std::os::unix::fs::symlink("/dev/full", dir.join("samples.jsonl")).unwrap();
        store.disk_min_gb = 0;
        store.disk_flag = None;
        let field = Zp64::new(4611686018427387847);
        let (points, batch) = one_batch(&field);
        let error = store
            .append(&field, &points, &batch, &[0, 1])
            .expect_err("ENOSPC must be an error")
            .to_string();
        assert!(
            error.contains("samples.jsonl") && error.contains("write failed"),
            "{error}"
        );
        // R-B2: a storage stop (reduce-files keeps the chunk retryable)
        assert!(
            super::super::super::resume::take_storage_stop()
                .is_some_and(|s| s.contains("samples.jsonl"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Gate note: a store that exists but cannot be read is refused at open,
    /// never taken as empty (here `samples.jsonl` is a directory).
    #[test]
    fn an_unreadable_store_is_refused_not_empty() {
        let _serial = super::super::super::resume::STORAGE_STOP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = super::super::super::resume::take_storage_stop();
        let dir = store_dir("unreadable");
        std::fs::create_dir(dir.join("samples.jsonl")).unwrap();
        let error = PointStore::open(&dir, [7; 32], None)
            .err()
            .expect("an unreadable store must be refused")
            .to_string();
        assert!(error.contains("cannot be read"), "{error}");
        // R-B2: a storage stop (reduce-files keeps the chunk retryable)
        assert!(
            super::super::super::resume::take_storage_stop()
                .is_some_and(|s| s.contains("samples.jsonl"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Third gate (b): a torn final line is dropped (and cut), the complete
    /// lines are kept, and later appends start on a clean line.
    #[test]
    fn a_torn_final_line_is_dropped_not_refused() {
        let dir = store_dir("torn");
        let field = Zp64::new(4611686018427387847);
        let (points, batch) = one_batch(&field);
        let mut store = PointStore::open(&dir, [7; 32], None).unwrap();
        (store.disk_min_gb, store.disk_flag) = (0, None);
        store.append(&field, &points, &batch, &[0, 1]).unwrap();
        let path = dir.join("samples.jsonl");
        let whole = std::fs::read(&path).unwrap();
        // A short write of a second line.
        let mut torn = whole.clone();
        torn.extend_from_slice(&whole[..whole.len() / 2]);
        std::fs::write(&path, &torn).unwrap();
        let mut store = PointStore::open(&dir, [7; 32], None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), whole, "torn tail cut");
        assert!(
            store.lookup(&field, &points, &[0, 1]).is_some(),
            "complete line kept"
        );
        let other: Vec<Fe> = (8..12).map(|x| field.to_element(x)).collect();
        (store.disk_min_gb, store.disk_flag) = (0, None);
        store.append(&field, &other, &batch, &[0, 1]).unwrap();
        let mut store = PointStore::open(&dir, [7; 32], None).unwrap();
        assert!(store.lookup(&field, &other, &[0, 1]).is_some());
        assert!(store.lookup(&field, &points, &[0, 1]).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review W7: the composed lift and its raw fallback write the same file
    /// under two bindings; each skips the other's lines (not imported, not
    /// refused), and a line of any other binding is still refused. The raw
    /// binding is batch 5's.
    #[test]
    fn a_store_line_of_the_other_lift_is_skipped_not_imported() {
        let own = [5u8; 32];
        let (composed, raw) = (
            store_binding(&own, 11, true),
            store_binding(&own, 11, false),
        );
        let mut batch5 = blake3::Hasher::new();
        batch5.update(b"rustred.sampled-points.v1");
        batch5.update(&own);
        batch5.update(&11u64.to_le_bytes());
        assert_eq!(raw, *batch5.finalize().as_bytes(), "raw binding unchanged");
        assert_ne!(composed, raw);
        let dir = store_dir("other-lift");
        let field = Zp64::new(4611686018427387847);
        let (points, batch) = one_batch(&field);
        let mut store = PointStore::open(&dir, composed, Some(raw)).unwrap();
        (store.disk_min_gb, store.disk_flag) = (0, None);
        store.append(&field, &points, &batch, &[0, 1]).unwrap();
        let mut store = PointStore::open(&dir, raw, Some(composed)).unwrap();
        assert!(
            store.lookup(&field, &points, &[0, 1]).is_none(),
            "the composed lift's line is not imported by the raw lift"
        );
        let other: Vec<Fe> = (8..12).map(|x| field.to_element(x)).collect();
        (store.disk_min_gb, store.disk_flag) = (0, None);
        store.append(&field, &other, &batch, &[0, 1]).unwrap();
        let mut store = PointStore::open(&dir, composed, Some(raw)).unwrap();
        assert!(store.lookup(&field, &points, &[0, 1]).is_some());
        assert!(
            store.lookup(&field, &other, &[0, 1]).is_none(),
            "the raw lift's line is not imported by the composed lift"
        );
        let error = PointStore::open(&dir, [9; 32], Some(raw))
            .err()
            .expect("a line of another record must be refused")
            .to_string();
        assert!(error.contains("binding mismatch"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review G2: after a failed append (here ENOSPC: the store is briefly
    /// `/dev/full`, then a short write is left in the file as a quota or I/O
    /// error would leave it), the next append, as another worker of the same
    /// round would make it, is refused: the torn line stays the store's final
    /// line, which the next open drops, instead of a middle line, which it
    /// refuses.
    #[test]
    fn after_a_failed_append_the_store_refuses_further_appends() {
        let _serial = super::super::super::resume::STORAGE_STOP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = super::super::super::resume::take_storage_stop();
        let dir = store_dir("sticky-failure");
        let field = Zp64::new(4611686018427387847);
        let (points, batch) = one_batch(&field);
        let mut store = PointStore::open(&dir, [7; 32], None).unwrap();
        (store.disk_min_gb, store.disk_flag) = (0, None);
        store.append(&field, &points, &batch, &[0, 1]).unwrap();
        let path = dir.join("samples.jsonl");
        let whole = std::fs::read(&path).unwrap();
        std::fs::rename(&path, dir.join("kept")).unwrap();
        std::os::unix::fs::symlink("/dev/full", &path).unwrap();
        let other: Vec<Fe> = (8..12).map(|x| field.to_element(x)).collect();
        store
            .append(&field, &other, &batch, &[0, 1])
            .expect_err("ENOSPC must be an error");
        std::fs::remove_file(&path).unwrap();
        let mut torn = whole.clone();
        torn.extend_from_slice(&whole[..whole.len() / 2]);
        std::fs::write(&path, &torn).unwrap();
        let more: Vec<Fe> = (13..17).map(|x| field.to_element(x)).collect();
        let error = store
            .append(&field, &more, &batch, &[0, 1])
            .expect_err("an append after a failed one must be refused")
            .to_string();
        assert!(error.contains("earlier failed append"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), torn, "nothing appended");
        let mut store =
            PointStore::open(&dir, [7; 32], None).expect("the torn final line is dropped");
        assert_eq!(std::fs::read(&path).unwrap(), whole, "torn tail cut");
        assert!(store.lookup(&field, &points, &[0, 1]).is_some());
        let _ = super::super::super::resume::take_storage_stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The low-disk flag stops the store before it appends.
    #[test]
    fn a_low_disk_flag_stops_the_store_before_appending() {
        let _serial = super::super::super::resume::STORAGE_STOP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = super::super::super::resume::take_storage_stop();
        let dir = store_dir("lowdisk");
        let flag = dir.join("DISK_LOW");
        std::fs::write(&flag, "").unwrap();
        let field = Zp64::new(4611686018427387847);
        let (points, batch) = one_batch(&field);
        let mut store = PointStore::open(&dir, [7; 32], None).unwrap();
        store.disk_flag = Some(flag);
        let error = store
            .append(&field, &points, &batch, &[0, 1])
            .expect_err("low disk must stop")
            .to_string();
        assert!(error.contains("low disk"), "{error}");
        // R-B2: a storage stop (reduce-files keeps the chunk retryable)
        assert!(
            super::super::super::resume::take_storage_stop()
                .is_some_and(|s| s.contains("samples.jsonl"))
        );
        assert!(!dir.join("samples.jsonl").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batches_fill_whole_waves_within_the_width_bounds() {
        let options = SampledOptions::default();
        let batches = |points, primes, threads| {
            Schedule::with_floor(&options, threads, None, 4, 1).batches(points, primes)
        };
        // 5L zero momentum: 906 points per prime, one wave when possible.
        assert_eq!(batches(906, 1, 1), 8);
        assert_eq!(batches(906, 1, 4), 8);
        assert_eq!(batches(906, 1, 10), 10);
        assert_eq!(batches(906, 1, 12), 12);
        assert_eq!(batches(906, 1, 16), 16);
        assert_eq!(batches(906, 2, 64), 32);
        // Small requests are never split below MIN_BATCH_POINTS (memlow3:
        // was an eighth of batch_points, 16).
        assert_eq!(batches(33, 1, 10), 8);
        assert_eq!(batches(10, 1, 10), 2);
        assert_eq!(batches(7, 1, 10), 1);
        assert_eq!(batches(64, 3, 4), 2);
        // memlow3 (c): the discovery growth rounds (16 / 20 / 25 / 31 points)
        // run as several batches; one thread keeps one batch.
        for (points, expected) in [(16, 4), (20, 5), (25, 6), (31, 7)] {
            assert_eq!(batches(points, 1, 8), expected, "{points}");
            assert_eq!(batches(points, 1, 1), 1, "{points}");
        }
    }

    /// memlow3: under a bound on the points in flight the batches are cut so
    /// that the lanes share the bound, and no more of them run at once than
    /// it allows; without a bound the schedule is the thread rule.
    #[test]
    fn a_points_bound_narrows_the_batches_and_limits_the_running_ones() {
        let options = SampledOptions::default();
        // The heavy class (155 points per prime) at 16 threads within 176
        // points: 16 batches of 10 points, all running.
        let schedule = Schedule::with_floor(&options, 16, Some(176), 4, 1);
        assert_eq!((schedule.lanes(), schedule.widest), (16, 11));
        assert_eq!(schedule.batches(155, 1), 16);
        assert_eq!(schedule.running(155usize.div_ceil(16)), 16);
        // At 48 threads the bound leaves 44 lanes of 4 points.
        let schedule = Schedule::with_floor(&options, 48, Some(176), 4, 1);
        assert_eq!((schedule.lanes(), schedule.widest), (44, 4));
        assert_eq!(schedule.batches(155, 1), 39);
        assert_eq!(schedule.running(4), 44);
        // A bound of 5 points: one batch of at most 5 points at a time.
        let schedule = Schedule::with_floor(&options, 8, Some(5), 4, 1);
        assert_eq!(
            (schedule.lanes(), schedule.narrowest, schedule.widest),
            (1, 4, 5)
        );
        assert_eq!(schedule.batches(64, 1), 13);
        assert_eq!(schedule.running(5), 1);
        // A bound below the narrowest batch narrows it.
        let schedule = Schedule::with_floor(&options, 8, Some(3), 4, 1);
        assert_eq!(
            (schedule.lanes(), schedule.narrowest, schedule.widest),
            (1, 3, 3)
        );
        assert_eq!(schedule.batches(64, 1), 22);
        // A bound that does not bind changes nothing.
        assert_eq!(
            Schedule::with_floor(&options, 8, Some(1 << 20), 4, 1).batches(155, 1),
            Schedule::with_floor(&options, 8, None, 4, 1).batches(155, 1)
        );
        // Every cut keeps its batches within the bound, whatever the threads.
        for threads in [1, 2, 3, 8, 16, 33, 48, 128] {
            for bound in [1, 2, 7, 8, 9, 16, 64, 100, 155, 176, 310, 1000] {
                for floor in [4, 8] {
                    let schedule =
                        Schedule::with_floor(&options, threads, Some(bound), floor, floor);
                    for points in [1, 2, 16, 20, 25, 31, 43, 64, 123, 155, 160, 906] {
                        for primes in [1, 2, 3, 4] {
                            let batches = schedule.batches(points, primes);
                            let width = schedule.width(points, batches, primes);
                            assert!(batches >= 1 && width <= bound.max(1));
                            assert!(schedule.running(width) * width <= bound.max(1));
                            assert!(schedule.running(width) <= threads);
                        }
                    }
                }
            }
        }
        // On a machine with the 8-point vector packet the narrowest batch is
        // the packet: a 16-point growth round runs as 2 batches at 8 threads.
        let packet = Schedule::with_floor(&options, 8, None, 8, 8);
        assert_eq!((packet.narrowest, packet.batches(16, 1)), (8, 2));
        // ... and widths are whole packets where the bound and batch_points
        // allow: 155 points over 16 batches are 10 batches of 16, not 16 of 10.
        let packet = Schedule::with_floor(&options, 16, None, 8, 8);
        assert_eq!(packet.batches(155, 1), 16);
        assert_eq!(packet.width(155, 16, 1), 16);
        assert_eq!(packet.width(123, 16, 1), 8);
        // A bound of 12 points (one lane): 8-point batches, not 10.
        assert_eq!(
            Schedule::with_floor(&options, 16, Some(12), 8, 8).width(155, 16, 1),
            8
        );
        assert_eq!(
            Schedule::with_floor(&options, 16, None, 4, 1).width(155, 16, 1),
            10
        );
        // p55 (43 points per prime) within 27 points at 16 threads (measured
        // on an EPYC 9654 with 447297478: one 16-point batch at a time):
        // three lanes of 8 points.
        let bound = Schedule::with_floor(&options, 16, Some(27), 8, 8);
        let batches = bound.batches(43, 1);
        let width = bound.width(43, batches, 1);
        assert_eq!((bound.lanes(), width, bound.running(width)), (3, 8, 3));
        // Without a bound, two primes of 43 points at 32 threads: 8-point
        // batches (one wave of 12) rather than 16 (one wave of 6).
        let wide = Schedule::with_floor(&options, 32, None, 8, 8);
        assert_eq!(wide.width(43, wide.batches(43, 2), 2), 8);
        // ... but 139 points at 8 threads: 6 batches of 24 (one wave) rather
        // than 9 of 16 (two waves).
        let eight = Schedule::with_floor(&options, 8, None, 8, 8);
        assert_eq!(eight.width(139, eight.batches(139, 1), 1), 24);
        // Every width is a whole number of packets where it exceeds one, and
        // the running batches keep within the bound.
        for threads in [1, 8, 16, 32, 48] {
            for bound in [None, Some(9), Some(27), Some(64), Some(100), Some(128)] {
                let schedule = Schedule::with_floor(&options, threads, bound, 8, 8);
                for points in [9, 16, 25, 31, 43, 64, 123, 139, 155] {
                    for primes in [1, 2, 3] {
                        let batches = schedule.batches(points, primes);
                        let width = schedule.width(points, batches, primes);
                        assert!(
                            width <= 8 || width % 8 == 0,
                            "{threads} {bound:?} {points} {primes}"
                        );
                        if let Some(bound) = bound {
                            assert!(schedule.running(width) * width <= bound);
                        }
                    }
                }
            }
        }
        assert_eq!(
            min_width_floor(),
            MIN_BATCH_POINTS.max(super::super::simd::packet_points())
        );
    }

    /// `RUSTRED_SAMPLED_SHARD=k/N`: shard k of N with 0 <= k < N; unset or
    /// empty is no shard; everything else is refused with its reason, as is a
    /// missing, malformed or zero `RUSTRED_SAMPLED_SHARD_PRIMES`.
    #[test]
    fn a_shard_setting_is_k_of_n_or_refused() {
        assert_eq!(Shard::parse("0/1"), Ok((0, 1)));
        assert_eq!(Shard::parse("2/3"), Ok((2, 3)));
        assert_eq!(Shard::parse(" 1 / 4 "), Ok((1, 4)));
        for (bad, why) in [
            ("3/3", "k must be below N"),
            ("7/3", "k must be below N"),
            ("0/0", "N must be at least 1"),
            ("1", "expected k/N"),
            ("a/3", "k is not"),
            ("-1/3", "k is not"),
            ("1/b", "N is not"),
            ("/3", "k is not"),
            ("1/", "N is not"),
            ("1/2/3", "N is not"),
        ] {
            let refused = Shard::parse(bad).expect_err(bad);
            assert!(
                refused.contains(why) && refused.contains(bad),
                "{bad}: {refused}"
            );
        }
        assert_eq!(Shard::from_values(None, Some("3"), None), Ok(None));
        assert_eq!(Shard::from_values(Some(""), None, None), Ok(None));
        assert!(Shard::from_values(Some("3/3"), None, None).is_err());
        // RUSTRED_SAMPLED_SHARD_PRIMES is required with a shard, at least 1.
        for primes in [None, Some(""), Some(" "), Some("x"), Some("0"), Some("-2")] {
            assert!(
                Shard::from_values(Some("1/2"), primes, None)
                    .expect_err("primes")
                    .contains("RUSTRED_SAMPLED_SHARD_PRIMES"),
                "{primes:?}"
            );
        }
        assert_eq!(
            Shard::from_values(Some("1/2"), Some("3"), Some("/stop".into())),
            Ok(Some(Shard {
                index: 1,
                count: 2,
                primes: 3,
                stop: Some("/stop".into()),
            }))
        );
        assert_eq!(
            Shard::from_values(Some("0/1"), Some(" 1 "), None),
            Ok(Some(Shard {
                index: 0,
                count: 1,
                primes: 1,
                stop: None,
            }))
        );
    }

    /// Option E: the settings: unset is off; `k/N` needs a total of at least
    /// N points; malformed values, `k >= N` and both shard kinds are refused,
    /// each naming the variable; the slices of N shards cover the total.
    #[test]
    fn a_prime1_shard_setting_is_k_of_n_with_a_total_or_refused() {
        assert_eq!(Prime1Shard::from_values(None, None, None), Ok(None));
        assert_eq!(Prime1Shard::from_values(Some(" "), Some("5"), None), Ok(None));
        let shard = Prime1Shard::from_values(Some("1/3"), Some(" 10 "), None).unwrap().unwrap();
        assert_eq!((shard.index, shard.count, shard.points), (1, 3, 10));
        let mut covered = vec![];
        for index in 0..3 {
            let (from, to) = Prime1Shard { index, ..shard.clone() }.range();
            covered.extend(from..to);
        }
        assert_eq!(covered, (0..10).collect::<Vec<_>>());
        for (value, points, other) in [
            ("3/3", Some("10"), None),
            ("1", Some("10"), None),
            ("a/3", Some("10"), None),
            ("1/3", None, None),
            ("1/3", Some("2"), None),
            ("1/3", Some("ten"), None),
            ("1/3", Some("10"), Some("0/2")),
        ] {
            let refused = Prime1Shard::from_values(Some(value), points, other).unwrap_err();
            assert!(refused.starts_with("RUSTRED_SAMPLED_PRIME1_SHARD="), "{value}: {refused}");
        }
    }

    /// Option E end to end at the source: two prime-1 shards, each from its
    /// own store, replay and store exactly their slice of the first `total`
    /// points of the first stream prime (bit for bit the default replay's
    /// values); the merged stores give every batch of those points to a
    /// main job's lookup (the same binding); a resubmitted shard replays
    /// nothing; without a store a shard is refused.
    #[test]
    fn prime1_shards_store_their_slices_and_the_merged_store_serves_the_main_job() {
        use super::super::field::DenseRational;
        use super::super::{CONSTANT_FLAG, CoefRef, Op, OpTag};
        use symbolica::prelude::Integer;
        let count = 60usize;
        let polynomials: Vec<DenseRational> = (0..count)
            .map(|k| DenseRational {
                numerator: vec![Integer::from(k as i64 + 1), Integer::one()],
                denominator: vec![Integer::from(-(k as i64) - 2), Integer::from(3)],
            })
            .collect();
        let mut ops = vec![
            Op::new(OpTag::Init, 0, CoefRef(CONSTANT_FLAG)),
            Op::new(OpTag::Pop, 0, CoefRef(CONSTANT_FLAG)),
        ];
        for k in 0..count as u32 {
            ops.push(Op::new(OpTag::TermAdd, k % 2, CoefRef(k)));
        }
        let trace = Trace {
            ops: ops.into(),
            constants: vec![(Integer::from(5), Integer::from(7))],
            polynomials: polynomials.into(),
            slots: 1,
            terminal_slots: 2,
            phase_starts: vec![],
            window: Default::default(),
        };
        let slots = [0usize, 1];
        let seed = 11;
        let total = 40;
        let executor = Executor::new(2).unwrap();
        let binding = [7u8; 32];
        let prime = super::super::lift::reconstruction_primes(seed, 1).unwrap()[0];
        let field = Zp64::new(prime);
        let expected: Vec<u64> = first_points(seed, prime, total);
        let run = |dir: &std::path::Path, index: usize| -> String {
            let store = PointStore::open(dir, binding, None).unwrap();
            let mut source = SampledSource::new(
                &trace,
                &slots,
                SampledOptions::default(),
                seed,
                None,
                Some(store),
                None,
            );
            let shard = Prime1Shard {
                index,
                count: 2,
                points: total,
            };
            let mut statistics = ModularStatistics::default();
            source
                .prime1_shard(&shard, &executor, &mut statistics)
                .to_string()
        };
        let lines = |dir: &std::path::Path| -> Vec<String> {
            std::fs::read_to_string(dir.join("samples.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        };
        let mut merged = vec![];
        for index in 0..2 {
            let dir = store_dir(&format!("prime1-{index}"));
            let summary = run(&dir, index);
            let (from, to) = (index * total / 2, (index + 1) * total / 2);
            assert!(
                summary.contains(&format!("sampled prime-1 shard {index}/2: points {from}..{to} of the first {total}"))
                    && summary.contains("0 read back"),
                "{summary}"
            );
            let own = lines(&dir);
            assert!(!own.is_empty(), "{summary}");
            // its slice exactly: every stored point is one of its slice
            let store = PointStore::open(&dir, binding, None).unwrap();
            let mut stored: Vec<u64> = store.points.keys().map(|&(p, x)| {
                assert_eq!(p, prime);
                x
            }).collect();
            stored.sort_unstable();
            let mut slice = expected[from..to].to_vec();
            slice.sort_unstable();
            assert_eq!(stored, slice, "shard {index}: its slice");
            // resubmitted: everything read back, nothing appended
            let again = run(&dir, index);
            assert!(again.contains(" 0 of ") && !again.contains(" 0 read back"), "{again}");
            assert_eq!(lines(&dir), own, "a resubmitted shard appends nothing");
            merged.extend(own);
            let _ = std::fs::remove_dir_all(&dir);
        }
        let main = store_dir("prime1-main");
        let text: String = merged.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(main.join("samples.jsonl"), text).unwrap();
        let mut store = PointStore::open(&main, binding, None).unwrap();
        let points: Vec<Fe> = expected.iter().map(|&x| field.to_element(x)).collect();
        let reference = super::super::replay::replay_default(&trace, &field, &points)
            .ok()
            .expect("a clean replay");
        for (from, to) in [(0, total), (0, 8), (13, 29), (32, 40)] {
            let batch = store
                .lookup(&field, &points[from..to], &slots)
                .expect("every first-prime point of the shards is stored");
            let width = to - from;
            for t in 0..2 {
                assert_eq!(
                    batch.values[t * width..(t + 1) * width],
                    reference.values[t * total + from..t * total + to],
                    "terminal {t}, points {from}..{to}"
                );
            }
            assert_eq!(batch.good, reference.good[from..to]);
        }
        let beyond: Vec<Fe> = first_points(seed, prime, total + 1)[total..]
            .iter()
            .map(|&x| field.to_element(x))
            .collect();
        assert!(store.lookup(&field, &beyond, &slots).is_none(), "only the first {total} points");
        let _ = std::fs::remove_dir_all(&main);
        // no store: refused
        let mut source = SampledSource::new(&trace, &slots, SampledOptions::default(), seed, None, None, None);
        let shard = Prime1Shard { index: 0, count: 2, points: total };
        let refused = source
            .prime1_shard(&shard, &executor, &mut ModularStatistics::default())
            .to_string();
        assert!(refused.contains("refused") && refused.contains("RUSTRED_RESUME_DIR"), "{refused}");
    }

    /// B5 (sym-5a9c-b4b5): a shifted solve interpolates only the middle of a
    /// Taylor form (as many nodes as unknowns, then the checks) and returns
    /// the numerator; a form without unknowns only checks; a wrong form (its
    /// constant moved by one) is refuted, and as an [`Interpolation`] falls
    /// back to S1's Newton with the same result; points at zero or at the
    /// center are skipped; low steps at mixed centers (7c2d58a22) solve the
    /// same way; a prime dividing a known denominator gives no solve.
    #[test]
    fn b5_a_shifted_solve_interpolates_the_middle_and_a_wrong_form_is_refuted() {
        let f = Zp64::new(S1_PRIME);
        let q = |v: i64| Rational::from(v);
        // N(x) = x (sum_{k <= 18} b_k (x - 2)^k), b_k = k + 1 except b_7..b_11.
        let b: Vec<Rational> = (0..=18i64)
            .map(|k| q(if (7..12).contains(&k) { 1000 + k } else { k + 1 }))
            .collect();
        let mut steps: Vec<(i64, Rational)> = b.iter().map(|value| (2, value.clone())).collect();
        for step in &mut steps[7..12] {
            step.1 = Rational::zero();
        }
        let form = Taylor {
            center: 2,
            power: 1,
            steps,
            low: 7,
            unknowns: 5,
        };
        let full = Taylor {
            steps: b.iter().map(|value| (2, value.clone())).collect(),
            low: 19,
            unknowns: 0,
            ..form.clone()
        };
        let numerator: Poly = full
            .expand()
            .unwrap()
            .iter()
            .map(|r| field::reduce(&f, r.numerator_ref()))
            .collect();
        let denominator: Poly = vec![f.to_element(3), f.one()]; // x + 3
        let xs: Vec<Fe> = (10..60u64).map(|x| f.to_element(x)).collect();
        let ys: Vec<Fe> = xs
            .iter()
            .map(|&x| f.div(&field::horner(&f, &numerator, x), &field::horner(&f, &denominator, x)))
            .collect();
        let values = |i: usize| Some(f.mul(&ys[i], &field::horner(&f, &denominator, xs[i])));
        let mut solve = ShiftedSolve::new(&f, &form).unwrap();
        assert!(matches!(solve.feed(&f, &xs[..5], values, 2), Fed::Open));
        assert!(matches!(solve.feed(&f, &xs[..7], values, 2), Fed::Done));
        assert_eq!(solve.nodes(), 5);
        assert_eq!(solve.result.as_ref(), Some(&numerator));
        // points at zero and at the center (factor zero) solve nothing: skipped
        let singular: Vec<Fe> = [0u64, 2].into_iter().map(|x| f.to_element(x)).chain(xs.iter().copied()).collect();
        let at_singular = |i: usize| Some(field::horner(&f, &numerator, singular[i]));
        let mut solve = ShiftedSolve::new(&f, &form).unwrap();
        assert!(matches!(solve.feed(&f, &singular[..8], at_singular, 2), Fed::Open));
        assert!(matches!(solve.feed(&f, &singular[..9], at_singular, 2), Fed::Done));
        assert_eq!((solve.nodes(), solve.result.as_ref()), (5, Some(&numerator)));
        // mixed centers (7c2d58a22): the low steps alternating at 2 and -1;
        // the middle interpolated, a point at a low center skipped
        let mixed_full = Taylor {
            steps: b.iter().enumerate().map(|(k, v)| (if k < 7 && k % 2 == 1 { -1 } else { 2 }, v.clone())).collect(),
            low: 19,
            unknowns: 0,
            ..form.clone()
        };
        let mut mixed = mixed_full.clone();
        for step in &mut mixed.steps[7..12] {
            step.1 = Rational::zero();
        }
        mixed.low = 7;
        mixed.unknowns = 5;
        let mixed_numerator: Poly = mixed_full
            .expand()
            .unwrap()
            .iter()
            .map(|r| field::reduce(&f, r.numerator_ref()))
            .collect();
        assert_ne!(mixed_numerator, numerator);
        let at_mixed = |xs: &[Fe], i: usize| Some(field::horner(&f, &mixed_numerator, xs[i]));
        let minus_one: Vec<Fe> = std::iter::once(f.neg(&f.one())).chain(xs.iter().copied()).collect();
        let mut solve = ShiftedSolve::new(&f, &mixed).unwrap();
        assert!(matches!(solve.feed(&f, &minus_one[..8], |i| at_mixed(&minus_one, i), 2), Fed::Done));
        assert_eq!((solve.nodes(), solve.result.as_ref()), (5, Some(&mixed_numerator)));
        let mut solve = ShiftedSolve::new(&f, &full).unwrap();
        assert!(matches!(solve.feed(&f, &xs, values, 2), Fed::Done));
        assert_eq!((solve.nodes(), solve.result.as_ref()), (0, Some(&numerator)));
        for wrong in [&form, &full, &mixed] {
            let mut wrong = wrong.clone();
            wrong.steps[0].1 = &wrong.steps[0].1 + &Rational::one();
            let mut solve = ShiftedSolve::new(&f, &wrong).unwrap();
            assert!(matches!(solve.feed(&f, &xs, values, 2), Fed::Refuted));
            let mut state = Interpolation::Shifted {
                solve: ShiftedSolve::new(&f, &wrong).unwrap(),
                denominator: denominator.clone(),
                limit: numerator.len(),
            };
            assert!(state.feed(&f, &xs, &ys, 2));
            assert!(matches!(state, Interpolation::Known { .. }));
            assert_eq!(state.result(&f), Some(reduced_known(&f, &numerator, &denominator)));
        }
        let mut divided = form.clone();
        divided.steps[0].1 = Rational::from((Integer::one(), Integer::from(S1_PRIME)));
        assert!(ShiftedSolve::new(&f, &divided).is_none());
    }
}

/// replay-recon-opt: the reconstruction harness on real five-loop rows
/// (ignored tests; see the file).
#[cfg(test)]
#[path = "recon_bench.rs"]
mod recon_bench;
