//! Black-box interface, settings, reports and errors of the univariate
//! reconstruction of many functions that one probe evaluates together
//! ([`reconstruct_univariate`](super::reconstruct_univariate), on Symbolica's
//! reconstructor, see [`super::engine`]; FireFly, arXiv:1904.00009; Kira 2,
//! arXiv:2008.06494 §2.2, where the probe is a numeric solve and the
//! functions are the master coefficients of the requested integrals).
//!
//! Probes come in bunches of points that share one black-box traversal
//! (FireFly 2, arXiv:2004.01463 §3.1); bunches of one round run in
//! parallel (Rayon). A probe failure at a point (an unlucky point) discards
//! that point only. Probe values can be logged and replayed ([`ProbeLog`]):
//! the points follow from the seed and the prime, so a resumed run re-reads
//! exactly the probes it needs. A failed point is logged as failed and stays
//! failed on resume, so black boxes must report only deterministic failures
//! (poles), never transient ones.
//!
//! Acceptance strength: a wrong function passes the final check with
//! probability at most about `((dN + dD + dN' + dD') / p)^verify_points`
//! (degrees of the true and of the wrong function, `p` the fresh prime,
//! Schwartz-Zippel), plus an order-`1/p` chance that the fresh prime divides
//! every coefficient difference. With the default 2 points at a prime near
//! `2^62` this is negligible for degrees in the hundreds.
//!
//! Contracts checked at run time (typed errors, never a panic or a hang):
//! the black box and the verifier report the same number of outputs and
//! return one result per point and one value per output; caller primes are
//! primes of at least 16 bits and each is used once; the points of a prime
//! are capped by `max_points_per_prime`.

use std::collections::BTreeMap;
use std::fmt;

use rand::{SeedableRng, rngs::StdRng};
use symbolica::domains::rational::Rational;

use super::rational::RationalFunction;

/// Why a probe at one point is unusable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProbeFailure(pub &'static str);

impl ProbeFailure {
    /// The value is not available here (it is computed elsewhere): the
    /// reconstruction stops with [`ReconstructionError::Absent`], which lists
    /// every point it asked for that was absent. Never logged.
    pub const ABSENT: Self = Self("absent");
}

/// Values of every function at one point, or the failure.
pub type ProbeResult = Result<Vec<u64>, ProbeFailure>;

/// A black box evaluating all functions at points of one free variable.
pub trait BlackBox: Sync {
    type Prime: PrimeBlackBox;
    /// Number of functions (fixed order).
    fn outputs(&self) -> usize;
    /// Prepare one prime; `None` when the prime is unusable (for example
    /// an input coefficient has a pole modulo it).
    fn at_prime(&self, prime: u64) -> Option<Self::Prime>;
}

/// The black box at one prime.
pub trait PrimeBlackBox: Sync + Send {
    /// Evaluate one bunch of distinct points (canonical residues).
    fn probe(&self, xs: &[u64]) -> Vec<ProbeResult>;
}

/// Records and replays probe values (checkpoints).
pub trait ProbeLog: Send {
    /// Probes recorded earlier at `prime`: `(x, values)`, `None` for a
    /// failed point.
    /// A log that belongs to another black box, or a corrupted one, is an
    /// error: it must never be mixed in.
    fn load(&mut self, prime: u64) -> std::io::Result<Vec<(u64, Option<Vec<u64>>)>>;
    /// Append new probes at `prime`.
    fn record(&mut self, prime: u64, probes: &[(u64, Option<Vec<u64>>)]) -> std::io::Result<()>;
}

/// Settings of [`reconstruct_univariate`](super::reconstruct_univariate).
#[derive(Clone, Debug)]
pub struct UnivariateOptions {
    /// Points per black-box call.
    pub bunch: usize,
    /// Bunches evaluated in parallel per round. A round (`bunch *
    /// parallel_bunches` points) is probed and logged before the next one is
    /// probed.
    pub parallel_bunches: usize,
    /// Probe points evaluated per prime at most (incl. failed ones).
    pub max_points_per_prime: usize,
    /// Image primes at most; Symbolica's limit, which also counts its check
    /// primes, is twice it. A function that is not reconstructed within it,
    /// also after the leave-one-prime-out retry ([`super::engine`]), ends in
    /// [`ReconstructionError::OutOfPrimes`]: a loud failure, never a wrong
    /// result.
    pub max_primes: usize,
    /// Fresh points of the fresh verification prime.
    pub verify_points: usize,
    /// Verification rounds before giving up.
    pub max_verifications: usize,
    pub seed: u64,
    /// Prime list, used in order; `None` for [`reconstruction_primes`].
    pub primes: Option<Vec<u64>>,
    /// Test hook: the first points of the first prime (for example a
    /// known pole). They are probed like any other point.
    #[doc(hidden)]
    pub forced_points: Vec<Rational>,
    /// Learn the linear factors with small rational roots
    /// ([`super::factors`]) of every function's denominator from its image
    /// modulo the first image prime and pass them to Symbolica as
    /// denominator hints of that function.
    pub split_denominators: bool,
    /// Factors that may divide the denominators of all functions
    /// (Symbolica's `denominator_hint`), for example from the structure of
    /// the black box.
    pub denominator_hints: Vec<super::engine::DenominatorHint>,
    /// Factors that may divide the denominator of one function, by its index
    /// (Symbolica's `output_denominator_hint`).
    pub output_denominator_hints: Vec<(usize, super::engine::DenominatorHint)>,
}

impl Default for UnivariateOptions {
    fn default() -> Self {
        Self {
            bunch: 8,
            parallel_bunches: 1,
            max_points_per_prime: 4096,
            max_primes: 16,
            verify_points: 2,
            max_verifications: 3,
            seed: 0x7265_636f_6e73_7472,
            primes: None,
            forced_points: Vec::new(),
            split_denominators: false,
            denominator_hints: Vec::new(),
            output_denominator_hints: Vec::new(),
        }
    }
}

/// `count` primes below `2^62`, descending, skipping `2^61 - 1` (the
/// structure-sample prime of the LiteRed lane, `solver::litered::DEFAULT_PRIME`):
/// FireFly-style large word-size primes for which the sum of two residues
/// fits in 64 bits. The same list as `solver::litered::reconstruction_primes`.
pub fn reconstruction_primes(count: usize) -> Vec<u64> {
    let mut primes = Vec::with_capacity(count);
    let mut candidate = (1u64 << 62) - 1;
    while primes.len() < count {
        if candidate != (1u64 << 61) - 1
            && symbolica::domains::integer::Integer::from(candidate).is_prime(0)
        {
            primes.push(candidate);
        }
        candidate -= 2;
    }
    primes
}

/// Smallest caller prime accepted (16 bits): smaller primes have too few
/// residues for useful point budgets and too high unlucky-point rates.
pub const MIN_PRIME: u64 = 1 << 16;

/// Per-prime statistics.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PrimeReport {
    pub prime: u64,
    /// Functions still open at the start of the prime (set at the first
    /// prime: every function).
    pub open: usize,
    /// Of those, interpolated without known degrees (set at the first
    /// prime: every function).
    pub interpolated: usize,
    /// Points evaluated (incl. failed and replayed ones).
    pub points: usize,
    pub good_points: usize,
    /// Replayed from the probe log.
    pub replayed: usize,
    pub failures: BTreeMap<String, usize>,
    /// Functions accepted after this prime.
    pub accepted: usize,
    /// Counters of the former FireFly driver, kept for the solution format
    /// of the sector-box harness: always 0.
    pub misfits: usize,
    pub unfinished: usize,
    pub polynomial_fits: usize,
}

/// Verification statistics of one fresh prime.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VerificationReport {
    pub prime: u64,
    pub points: usize,
    pub failed_points: usize,
    pub failed_functions: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReconstructionReport {
    pub functions: usize,
    pub zero_functions: usize,
    pub primes: Vec<PrimeReport>,
    /// Primes the black box refused.
    pub skipped_primes: Vec<u64>,
    pub verifications: Vec<VerificationReport>,
    /// Functions recovered by leaving one prime out.
    pub recovered: usize,
    /// Symbolica's `support_resets`: restarts of the coefficient lifting
    /// because the support of an image changed (for example at an unlucky
    /// prime).
    pub shape_changes: usize,
    pub max_numerator_degree: usize,
    pub max_denominator_degree: usize,
    /// Most primes any function needed.
    pub max_primes_per_function: usize,
    /// Functions of the last reconstruction over Q that had denominator
    /// hints (given or learned, [`UnivariateOptions::split_denominators`]).
    pub known_denominators: usize,
    pub probe_seconds: f64,
    pub reconstruction_seconds: f64,
    pub verification_seconds: f64,
    /// Symbolica's points over all calls ([`reconstruct_univariate`](super::reconstruct_univariate)),
    /// including those that the probe log answered (`replayed_probes`).
    pub probes: usize,
    /// Of `probes`, the points that the probe log answered.
    pub replayed_probes: usize,
    /// Logged probes that no call asked for (for example those of another
    /// reconstruction engine).
    pub unused_replay_samples: usize,
    /// Batches that Symbolica asked the black box for.
    pub batches: usize,
    /// Symbolica reconstructions: the first, those that learn denominator
    /// factors, the leave-one-prime-out retries and those after a failed
    /// verification.
    pub calls: usize,
}

/// Result of [`reconstruct_univariate`](super::reconstruct_univariate).
#[derive(Clone, Debug)]
pub struct Reconstruction {
    pub functions: Vec<RationalFunction>,
    pub report: ReconstructionReport,
}

#[derive(Clone, Debug)]
pub enum ReconstructionError {
    /// `open` functions were not accepted within the prime budget.
    OutOfPrimes {
        open: usize,
        primes: usize,
    },
    /// Verification kept failing.
    Verification {
        rounds: usize,
        failed: usize,
    },
    /// No usable verification point (every fresh point failed).
    VerificationPoints {
        prime: u64,
    },
    Log(String),
    /// The black box or the verifier broke its contract (output count,
    /// results per point, values per output).
    BlackBox(String),
    /// Invalid options (for example a caller prime that is not a prime).
    InvalidOptions(String),
    /// The black box answered [`ProbeFailure::ABSENT`]: the points it lacks,
    /// per prime, in the order asked for. Probing them elsewhere into the
    /// [`ProbeLog`] and calling again continues the reconstruction.
    Absent {
        wanted: Vec<(u64, Vec<u64>)>,
    },
    /// More than `max_points_per_prime` points at one prime.
    PointBudget {
        prime: u64,
        points: usize,
    },
    /// A resource budget stopped the reconstruction between two rounds of
    /// probes ([`crate::resources::checkpoint`]); the probes so far are
    /// logged.
    Resources(crate::resources::ResourceLimitError),
    /// Symbolica refused the reconstruction of a function (for example its
    /// degree limit).
    Symbolica(String),
}

impl fmt::Display for ReconstructionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfPrimes { open, primes } => {
                write!(
                    f,
                    "{open} functions not reconstructed within {primes} primes"
                )
            }
            Self::Verification { rounds, failed } => write!(
                f,
                "fresh-prime verification failed {rounds} times ({failed} functions in the last round)"
            ),
            Self::VerificationPoints { prime } => {
                write!(f, "no usable verification point at prime {prime}")
            }
            Self::Log(message) => write!(f, "probe log: {message}"),
            Self::BlackBox(message) => write!(f, "black-box contract: {message}"),
            Self::InvalidOptions(message) => write!(f, "invalid options: {message}"),
            Self::Absent { wanted } => write!(
                f,
                "{} points absent at {} primes",
                wanted.iter().map(|(_, points)| points.len()).sum::<usize>(),
                wanted.len()
            ),
            Self::PointBudget { prime, points } => {
                write!(
                    f,
                    "{points} points at prime {prime} exceed the point budget"
                )
            }
            Self::Resources(error) => write!(f, "{error}"),
            Self::Symbolica(message) => write!(f, "symbolica: {message}"),
        }
    }
}

impl std::error::Error for ReconstructionError {}

/// The random stream of `(seed, prime, salt)` (SplitMix64 finaliser of the
/// three), for example the fresh verification points of a prime.
pub(super) fn prime_rng(seed: u64, prime: u64, salt: u64) -> StdRng {
    let mut z = seed ^ prime.rotate_left(17) ^ salt;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    StdRng::seed_from_u64(z ^ (z >> 31))
}

/// The contracts checked before the first probe: the same number of
/// outputs, caller primes that are primes of at least 16 bits.
pub(super) fn validate<B: BlackBox, V: BlackBox>(
    black_box: &B,
    verifier: &V,
    options: &UnivariateOptions,
) -> Result<(), ReconstructionError> {
    let outputs = black_box.outputs();
    if verifier.outputs() != outputs {
        return Err(ReconstructionError::BlackBox(format!(
            "the verifier has {} outputs, the black box {outputs}",
            verifier.outputs()
        )));
    }
    if let Some(primes) = &options.primes
        && let Some(&bad) = primes
            .iter()
            .find(|&&p| p < MIN_PRIME || !symbolica::domains::integer::Integer::from(p).is_prime(0))
    {
        return Err(ReconstructionError::InvalidOptions(format!(
            "caller prime {bad} is not a prime of at least 16 bits"
        )));
    }
    Ok(())
}
