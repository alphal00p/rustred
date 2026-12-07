//! Public selection of the Ordered scheduler's weight arithmetic.
//!
//! The canonical text form (`FromStr`/`Display`) is
//! `exact | modular_sampled[:key=value,...] | modular_polynomial[:key=value,...]
//! | tadic[:key=value,...]`
//! with keys equal to the field names of [`ModularCommon`] and of the mode's
//! options; `modular` is an alias of `modular_sampled`. `Display` prints the
//! fields that differ from their defaults; the alternate form (`{:#}`) prints
//! every field.
use std::fmt;
use std::str::FromStr;

/// How the Ordered scheduler combines frontier weights.
///
/// The scheduler's control flow (popped keys, selected rules, emitted children
/// and their exact step coefficients, guards) never depends on weight values,
/// except for exact-zero erasure of merged keys. Every mode therefore expands
/// the same keys, collects the same nonzero conditions and returns the same
/// exact terminal coefficients; the modes differ only in how the weights are
/// computed. The modular modes require a coefficient context with at most one
/// variable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OrderedWeightArithmetic {
    /// Exact normalized rational functions on the frontier (historical mode).
    #[default]
    Exact,
    /// Record the weight-independent trace once, carrying small modular probes
    /// for zero decisions, then replay the trace numerically over 64-bit prime
    /// fields at sample points and interpolate every terminal coefficient per
    /// prime (Thiele continued fractions). The images are lifted over Q by the
    /// shared modular driver (CRT, rational number reconstruction, one extra
    /// confirming prime, fresh-prime verification).
    ModularSampled(ModularCommon, SampledOptions),
    /// Record the trace once as `ModularSampled` does, then replay it with
    /// weights that are rational functions in `Z_p(d)` (partial fractions
    /// over a basis of the step-coefficient denominators' irreducible
    /// factors, no interpolation), several primes per replay. Every recorded
    /// erasure is checked to be exactly zero modulo each prime, and the
    /// per-prime images are lifted with the shared modular driver.
    ModularPolynomial(ModularCommon, PolynomialOptions),
    /// helper-vh2: record the trace once as the modular modes do, then replay
    /// it with weights that are truncated Laurent series in `t = d - d0` over
    /// `F_p` (`modular/tadic.rs`). The result is NOT an exact rational
    /// function: per output terminal and prime, the Laurent coefficients
    /// modulo `p` through a proved absolute precision. Only adapters that
    /// accept series outputs run it (`OrderedKernel::accepts_tadic`, the
    /// propagator library's `reduce_tadic`); every other caller fails closed.
    /// `ModularCommon::threads` replays primes in parallel; `seed` draws the
    /// primes and the erasure-check points; `max_primes` bounds the primes
    /// drawn; `verification_primes` is unused; `cross_check_exact` runs the
    /// exact arithmetic in the same pass and compares the Laurent expansion
    /// of every exact terminal with its series.
    Tadic(ModularCommon, TadicOptions),
}

/// Options shared by both modular arithmetics (the lift over Q).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModularCommon {
    /// Worker threads of the request. `1` runs everything on the calling
    /// thread: no thread pool is built and no thread is spawned. Larger
    /// values use one private pool per request, never the global rayon pool.
    /// Results are bit-identical for every value.
    pub threads: usize,
    /// Seed of the prime sequences and sample points (deterministic).
    pub seed: u64,
    /// Fresh primes, never used to build the lifted result, on which every
    /// lifted coefficient must agree before it is accepted.
    pub verification_primes: usize,
    /// Upper bound on all primes drawn by one request (reconstruction,
    /// verification and rejected primes); the request fails closed beyond it.
    pub max_primes: usize,
    /// Additionally run the exact arithmetic in the same pass, compare every
    /// zero-erasure decision and the final terminal map, and fail on any
    /// difference. Diagnostic only: costs the full exact run.
    pub cross_check_exact: bool,
    /// Sampled replay (`ModularSampled`, and `ModularPolynomial` lifts that
    /// switch to it; a lift that stays polynomial ignores it and says so once
    /// on stderr, the t-adic replay and exact arithmetic ignore it): the most
    /// sample points that the replay batches running
    /// at the same time may hold; 0 = no bound (the thread count decides).
    /// The rounds take fewer primes and narrower batches, and no more batches
    /// run together than the bound allows, whatever `threads` is; a bound
    /// below the verification points (one batch) is raised to them. Schedule
    /// only: results are bit-identical for every value. 0 takes the process
    /// default `RUSTRED_REPLAY_POINTS=<P>` when it is set
    /// ([`Self::replay_bounds`]).
    pub replay_points: usize,
    /// The same bound given as memory, in MiB, of the replay batches' per-point
    /// arrays (0 = none): converted into points with the trace's cost of one
    /// point, (peak slots + terminal slots + coefficient window rows) x 8
    /// bytes (the weights, the terminal accumulators and the windowed
    /// coefficient table, whose rows hold the polynomials live at once). The
    /// trace itself and the rest of the request (and the allocator's
    /// fragmentation) are not counted. With both bounds the smaller one
    /// applies. 0 takes the process default `RUSTRED_REPLAY_MEMORY_GB=<G>`
    /// (GiB, may be fractional) when it is set ([`Self::replay_bounds`]).
    pub replay_memory_mb: u64,
}

/// Parameters of [`OrderedWeightArithmetic::ModularSampled`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampledOptions {
    /// Maximum sample points evaluated by one replay batch; a batch holds
    /// `peak frontier slots x batch_points` field elements. Batches are made
    /// narrower (down to an eighth of this width) to fill the threads, and
    /// the first prime starts with half of it.
    pub batch_points: usize,
    /// Consecutive agreeing fresh points before a per-prime interpolation is
    /// accepted, and fresh points at which every lifted coefficient is
    /// checked on each verification prime.
    pub verification_points: usize,
    /// Upper bound on sample points per prime (fail closed).
    pub max_points_per_prime: usize,
}

/// Parameters of [`OrderedWeightArithmetic::ModularPolynomial`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PolynomialOptions {
    /// Most primes carried together, as lanes of every weight, by one replay
    /// of the trace. A round requests between `threads` and
    /// `max(threads, lanes)` primes and runs at least one replay per thread,
    /// so lanes share a replay only when there are fewer threads than lanes.
    pub lanes: usize,
    /// Representation of the weights over `Z_p(d)`.
    pub denominators: PolynomialDenominators,
    /// Upper bound on the degree in `d` of any weight denominator, and on
    /// the polynomial part (`Factorized`) or numerator (`Dense`) of a
    /// weight; requests beyond it fail closed.
    pub max_degree: usize,
}

/// Parameters of [`OrderedWeightArithmetic::Tadic`] (helper-vh2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TadicOptions {
    /// Expansion point: `t = d - d0`.
    pub d0: i64,
    /// Target absolute precision of every output: the coefficients of
    /// `t^k`, `k < order`, are known (`0`: the polar part; `1`: the polar
    /// part and the constant term). Callers that compose the terminals
    /// further (the library's basis rows) raise the target per terminal by
    /// the poles of the composition, so that `order` holds for the final
    /// outputs.
    pub order: i32,
    /// Usable primes to replay (one series per output and prime).
    pub primes: usize,
    /// Fresh points per prime at which every recorded erasure is checked
    /// (a numeric replay, as `ModularSampled` checks erasures).
    pub check_points: usize,
    /// Also expand every erased weight to this absolute precision and
    /// require its known coefficients to vanish (`None`: points only).
    pub erasure_check_order: Option<i32>,
    /// Most coefficients of one weight (fail closed beyond it).
    pub max_length: usize,
}

impl Default for TadicOptions {
    fn default() -> Self {
        Self {
            d0: 4,
            order: 1,
            primes: 1,
            check_points: 2,
            erasure_check_order: None,
            max_length: 1 << 12,
        }
    }
}

impl TadicOptions {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.primes == 0 {
            return Err("tadic primes must be positive".into());
        }
        if self.check_points == 0 {
            return Err("tadic check_points must be positive".into());
        }
        if self.max_length == 0 {
            return Err("tadic max_length must be positive".into());
        }
        // Planned precisions are stored as i16 (see `modular/tadic.rs`).
        let in_range = |value: i32| (-16_000..=16_000).contains(&value);
        if !in_range(self.order) || !self.erasure_check_order.is_none_or(in_range) {
            return Err("tadic order and erasure_check_order must be in -16000..=16000".into());
        }
        Ok(())
    }
}

/// Weight representation of [`OrderedWeightArithmetic::ModularPolynomial`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PolynomialDenominators {
    /// Partial fractions over a request-wide basis of the irreducible
    /// factors of the step-coefficient denominators: sums are
    /// coefficient-wise, with no common denominator and no gcd.
    #[default]
    Factorized,
    /// One reduced numerator and monic denominator per weight, normalized by
    /// a polynomial gcd after every operation (reference; slow for large
    /// requests).
    Dense,
}

impl Default for ModularCommon {
    fn default() -> Self {
        Self {
            threads: 1,
            seed: 0x6f72_6465_7265_6421,
            verification_primes: 1,
            max_primes: 256,
            cross_check_exact: false,
            replay_points: 0,
            replay_memory_mb: 0,
        }
    }
}

impl Default for SampledOptions {
    fn default() -> Self {
        Self {
            batch_points: 128,
            verification_points: 2,
            max_points_per_prime: 1 << 16,
        }
    }
}

impl Default for PolynomialOptions {
    fn default() -> Self {
        Self {
            lanes: 4,
            denominators: PolynomialDenominators::Factorized,
            max_degree: 1 << 14,
        }
    }
}

/// Upper bound on [`ModularCommon::threads`].
const MAX_THREADS: usize = 4096;

impl OrderedWeightArithmetic {
    /// `ModularSampled` with default options.
    pub fn modular_sampled() -> Self {
        Self::ModularSampled(ModularCommon::default(), SampledOptions::default())
    }

    /// `ModularPolynomial` with default options.
    pub fn modular_polynomial() -> Self {
        Self::ModularPolynomial(ModularCommon::default(), PolynomialOptions::default())
    }

    /// Canonical mode name: `exact`, `modular_sampled` or `modular_polynomial`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::ModularSampled(..) => "modular_sampled",
            Self::ModularPolynomial(..) => "modular_polynomial",
            Self::Tadic(..) => "tadic",
        }
    }

    /// Options of the modular lift, if any.
    pub fn common(&self) -> Option<&ModularCommon> {
        match self {
            Self::Exact => None,
            Self::ModularSampled(common, _)
            | Self::ModularPolynomial(common, _)
            | Self::Tadic(common, _) => Some(common),
        }
    }

    /// Worker threads used by the arithmetic (`1` for `Exact`).
    pub fn threads(&self) -> usize {
        self.common().map_or(1, |common| common.threads)
    }

    /// The same arithmetic with `threads` workers; `Exact` is unchanged.
    pub fn with_threads(mut self, threads: usize) -> Self {
        if let Self::ModularSampled(common, _)
        | Self::ModularPolynomial(common, _)
        | Self::Tadic(common, _) = &mut self
        {
            common.threads = threads;
        }
        self
    }

    /// Check every option; requests validate the selected arithmetic again
    /// before any work.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Exact => Ok(()),
            Self::ModularSampled(common, sampled) => {
                common.validate()?;
                sampled.validate()
            }
            Self::ModularPolynomial(common, polynomial) => {
                common.validate()?;
                polynomial.validate()
            }
            Self::Tadic(common, tadic) => {
                common.validate()?;
                tadic.validate()
            }
        }
    }
}

/// The process defaults of the replay bounds, read once from the environment:
/// `RUSTRED_REPLAY_POINTS=<P>` (a non-negative integer) and
/// `RUSTRED_REPLAY_MEMORY_GB=<G>` (non-negative GiB, may be fractional,
/// converted to MiB, at least 1); unset, empty or 0: no default. A value that
/// does not parse (e.g. "48G") is REFUSED: every modular request fails at its
/// start ([`ModularCommon::validate`]) with a message naming the variable,
/// instead of running without a bound. They reach every caller that leaves
/// [`ModularCommon::replay_points`] / [`ModularCommon::replay_memory_mb`] at 0:
/// library entry points, vakint, `p5l_library`, the examples.
fn environment_replay_bounds() -> Result<(usize, u64), String> {
    static BOUNDS: std::sync::OnceLock<Result<(usize, u64), String>> = std::sync::OnceLock::new();
    BOUNDS
        .get_or_init(|| {
            // memint1 (batch 5, MI-1): a value that is not UTF-8 is refused,
            // as for the engine switches (it was read as unset).
            for name in ["RUSTRED_REPLAY_POINTS", "RUSTRED_REPLAY_MEMORY_GB"] {
                if std::env::var_os(name).is_some() && std::env::var(name).is_err() {
                    return Err(format!("{name} is not UTF-8"));
                }
            }
            parse_replay_environment(
                std::env::var("RUSTRED_REPLAY_POINTS").ok().as_deref(),
                std::env::var("RUSTRED_REPLAY_MEMORY_GB").ok().as_deref(),
            )
        })
        .clone()
}

/// [`environment_replay_bounds`] of given values (`None`: unset).
fn parse_replay_environment(
    points: Option<&str>,
    memory_gb: Option<&str>,
) -> Result<(usize, u64), String> {
    let points = match points.map(str::trim).filter(|text| !text.is_empty()) {
        None => 0,
        Some(text) => text.parse::<usize>().map_err(|_| {
            format!(
                "RUSTRED_REPLAY_POINTS={text:?} is not a number of points (a non-negative integer, 0 = no bound)"
            )
        })?,
    };
    let memory_mb = match memory_gb.map(str::trim).filter(|text| !text.is_empty()) {
        None => 0,
        Some(text) => match text.parse::<f64>() {
            Ok(gb) if gb == 0.0 => 0,
            Ok(gb) if gb.is_finite() && gb > 0.0 => ((gb * 1024.0) as u64).max(1),
            _ => {
                return Err(format!(
                    "RUSTRED_REPLAY_MEMORY_GB={text:?} is not a number of GiB (e.g. 48 or 0.5; 0 = no bound)"
                ));
            }
        },
    };
    Ok((points, memory_mb))
}

impl ModularCommon {
    /// The replay bounds in force for this request, `(points, MiB)`: its own
    /// [`Self::replay_points`] / [`Self::replay_memory_mb`], each one that is 0
    /// replaced by the process default from the environment
    /// (`RUSTRED_REPLAY_POINTS`, `RUSTRED_REPLAY_MEMORY_GB`); 0 = no bound.
    /// The default holds for each request on its own (requests that run side
    /// by side have one bound each).
    /// An invalid process default is an error (see
    /// [`Self::check_replay_environment`]).
    pub fn replay_bounds(&self) -> Result<(usize, u64), String> {
        let (points, memory_mb) = environment_replay_bounds()?;
        Ok((
            if self.replay_points > 0 {
                self.replay_points
            } else {
                points
            },
            if self.replay_memory_mb > 0 {
                self.replay_memory_mb
            } else {
                memory_mb
            },
        ))
    }

    /// Whether `RUSTRED_REPLAY_POINTS` / `RUSTRED_REPLAY_MEMORY_GB` and the
    /// engine switches of `switches::CHECKED_NAMES` (window bytes, closure
    /// order, prefetch, staged Route, release of programs / memos by phase,
    /// shared-values spill, compact terms, sorted merge, journal window,
    /// replay SIMD, S1, and since batch 5 the release of memos by owner and of
    /// kernel memos and the cache budget) are unset or valid (also: UTF-8); a program can call
    /// it at its start to refuse a bad value before any work (every request
    /// refuses it anyway).
    pub fn check_replay_environment() -> Result<(), String> {
        environment_replay_bounds()?;
        super::switches::check()
    }

    /// The bound on the sampled replay's points in flight
    /// ([`Self::replay_bounds`]) for a trace whose one point costs
    /// `point_bytes`: `None` without a bound, else at least 1.
    pub(crate) fn replay_points_bound(&self, point_bytes: usize) -> Result<Option<usize>, String> {
        let (points, memory_mb) = self.replay_bounds()?;
        // chunk1: under the memory bound of a chunked call, the replay's
        // points take at most a share of the headroom left now (schedule
        // only: results are the same for every bound).
        let memory_mb = match crate::propagator::chunking::replay_headroom_mb() {
            Some(headroom) if memory_mb == 0 || headroom < memory_mb => {
                eprintln!(
                    "rustred p-chunk: replay memory bound {headroom} MiB (headroom under the chunk bound; configured {memory_mb} MiB)"
                );
                headroom
            }
            _ => memory_mb,
        };
        let by_points = (points > 0).then_some(points);
        let by_memory = (memory_mb > 0).then(|| {
            let bytes = u128::from(memory_mb) << 20;
            usize::try_from(bytes / point_bytes.max(1) as u128).unwrap_or(usize::MAX)
        });
        Ok(match (by_points, by_memory) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(usize::MAX).min(b.unwrap_or(usize::MAX)).max(1)),
        })
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.threads == 0 || self.threads > MAX_THREADS {
            return Err(format!("modular threads must be in 1..={MAX_THREADS}"));
        }
        if self.verification_primes == 0 {
            return Err("modular verification_primes must be positive".into());
        }
        // One prime builds a candidate, one confirms it, the rest verify.
        if self.max_primes < self.verification_primes + 2 {
            return Err("modular max_primes must be at least verification_primes + 2".into());
        }
        // The process default of the replay bound: a bad value is refused here,
        // at the start of every modular request, not run without a bound.
        environment_replay_bounds()?;
        Ok(())
    }
}

impl SampledOptions {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.batch_points < 2 || self.batch_points > 1 << 16 {
            return Err("modular batch_points must be in 2..=65536".into());
        }
        if self.verification_points == 0 {
            return Err("modular verification_points must be positive".into());
        }
        if self.max_points_per_prime < self.verification_points + 1 {
            return Err("modular max_points_per_prime must exceed verification_points".into());
        }
        Ok(())
    }
}

impl PolynomialOptions {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.lanes == 0 || self.lanes > 64 {
            return Err("modular_polynomial lanes must be in 1..=64".into());
        }
        if self.max_degree == 0 {
            return Err("modular_polynomial max_degree must be positive".into());
        }
        Ok(())
    }
}

/// Error of [`OrderedWeightArithmetic::from_str`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseOrderedWeightArithmeticError(String);

impl fmt::Display for ParseOrderedWeightArithmeticError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid ordered weight arithmetic: {}", self.0)
    }
}

impl std::error::Error for ParseOrderedWeightArithmeticError {}

impl PolynomialDenominators {
    fn name(self) -> &'static str {
        match self {
            Self::Factorized => "factorized",
            Self::Dense => "dense",
        }
    }
}

const COMMON_KEYS: &str = "threads, seed, verification_primes, max_primes, cross_check_exact, \
                           replay_points, replay_memory_mb";

fn parse_count(key: &str, value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .map_err(|e| format!("{key}={value}: {e}"))
}

fn parse_seed(value: &str) -> Result<u64, String> {
    match value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        Some(hex) => u64::from_str_radix(&hex.replace('_', ""), 16),
        None => value.parse::<u64>(),
    }
    .map_err(|e| format!("seed={value}: {e}"))
}

fn parse_flag(key: &str, value: &str) -> Result<bool, String> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!("{key}={value}: expected true or false")),
    }
}

/// Assign one shared option; `Ok(false)` when `key` is not a shared option.
fn assign_common(common: &mut ModularCommon, key: &str, value: &str) -> Result<bool, String> {
    match key {
        "threads" => common.threads = parse_count(key, value)?,
        "seed" => common.seed = parse_seed(value)?,
        "verification_primes" => common.verification_primes = parse_count(key, value)?,
        "max_primes" => common.max_primes = parse_count(key, value)?,
        // `cross_check` is the historical spelling.
        "cross_check_exact" | "cross_check" => common.cross_check_exact = parse_flag(key, value)?,
        "replay_points" => common.replay_points = parse_count(key, value)?,
        "replay_memory_mb" => {
            common.replay_memory_mb = value
                .parse::<u64>()
                .map_err(|e| format!("{key}={value}: {e}"))?
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn assign_sampled(sampled: &mut SampledOptions, key: &str, value: &str) -> Result<bool, String> {
    match key {
        // `batch`, `checks` and `max_points` are the historical spellings.
        "batch_points" | "batch" => sampled.batch_points = parse_count(key, value)?,
        "verification_points" | "checks" => sampled.verification_points = parse_count(key, value)?,
        "max_points_per_prime" | "max_points" => {
            sampled.max_points_per_prime = parse_count(key, value)?
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn assign_polynomial(
    polynomial: &mut PolynomialOptions,
    key: &str,
    value: &str,
) -> Result<bool, String> {
    match key {
        "lanes" => polynomial.lanes = parse_count(key, value)?,
        "denominators" => {
            polynomial.denominators = match value.to_ascii_lowercase().as_str() {
                "factorized" => PolynomialDenominators::Factorized,
                "dense" => PolynomialDenominators::Dense,
                _ => {
                    return Err(format!(
                        "denominators={value}: expected factorized or dense"
                    ));
                }
            }
        }
        "max_degree" => polynomial.max_degree = parse_count(key, value)?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn parse_i32(key: &str, value: &str) -> Result<i32, String> {
    value
        .parse::<i32>()
        .map_err(|e| format!("{key}={value}: {e}"))
}

fn assign_tadic(tadic: &mut TadicOptions, key: &str, value: &str) -> Result<bool, String> {
    match key {
        "d0" => {
            tadic.d0 = value
                .parse::<i64>()
                .map_err(|e| format!("{key}={value}: {e}"))?
        }
        "order" => tadic.order = parse_i32(key, value)?,
        "primes" => tadic.primes = parse_count(key, value)?,
        "check_points" => tadic.check_points = parse_count(key, value)?,
        "erasure_check_order" => {
            tadic.erasure_check_order = match value.to_ascii_lowercase().as_str() {
                "none" => None,
                _ => Some(parse_i32(key, value)?),
            }
        }
        "max_length" => tadic.max_length = parse_count(key, value)?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn parse(text: &str) -> Result<OrderedWeightArithmetic, String> {
    let text = text.trim();
    let (mode, options) = match text.split_once(':') {
        Some((mode, options)) => (mode.trim(), Some(options)),
        None => (text, None),
    };
    let mut items = Vec::new();
    for item in options
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        let (key, value) = item
            .split_once('=')
            .ok_or_else(|| format!("expected key=value, found {item:?}"))?;
        let key = key.trim().to_ascii_lowercase();
        if items.iter().any(|(seen, _): &(String, &str)| *seen == key) {
            return Err(format!("option {key} given twice"));
        }
        items.push((key, value.trim()));
    }
    let arithmetic = match mode.to_ascii_lowercase().as_str() {
        "exact" => {
            if let Some((key, _)) = items.first() {
                return Err(format!("exact takes no options, found {key}"));
            }
            OrderedWeightArithmetic::Exact
        }
        "modular_sampled" | "modular" => {
            let (mut common, mut sampled) = (ModularCommon::default(), SampledOptions::default());
            for (key, value) in &items {
                if !assign_common(&mut common, key, value)?
                    && !assign_sampled(&mut sampled, key, value)?
                {
                    return Err(format!(
                        "unknown modular_sampled option {key:?}; expected one of {COMMON_KEYS}, \
                         batch_points, verification_points, max_points_per_prime"
                    ));
                }
            }
            OrderedWeightArithmetic::ModularSampled(common, sampled)
        }
        "modular_polynomial" => {
            let (mut common, mut polynomial) =
                (ModularCommon::default(), PolynomialOptions::default());
            for (key, value) in &items {
                if !assign_common(&mut common, key, value)?
                    && !assign_polynomial(&mut polynomial, key, value)?
                {
                    return Err(format!(
                        "unknown modular_polynomial option {key:?}; expected one of {COMMON_KEYS}, \
                         lanes, denominators, max_degree"
                    ));
                }
            }
            OrderedWeightArithmetic::ModularPolynomial(common, polynomial)
        }
        "tadic" => {
            let (mut common, mut tadic) = (ModularCommon::default(), TadicOptions::default());
            for (key, value) in &items {
                if !assign_common(&mut common, key, value)?
                    && !assign_tadic(&mut tadic, key, value)?
                {
                    return Err(format!(
                        "unknown tadic option {key:?}; expected one of {COMMON_KEYS}, \
                         d0, order, primes, check_points, erasure_check_order, max_length"
                    ));
                }
            }
            OrderedWeightArithmetic::Tadic(common, tadic)
        }
        _ => {
            return Err(format!(
                "unknown mode {mode:?}; expected exact, modular_sampled[:key=value,...], \
                 modular_polynomial[:key=value,...] or tadic[:key=value,...]"
            ));
        }
    };
    arithmetic.validate()?;
    Ok(arithmetic)
}

impl FromStr for OrderedWeightArithmetic {
    type Err = ParseOrderedWeightArithmeticError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        parse(text).map_err(ParseOrderedWeightArithmeticError)
    }
}

/// `key=value` items of one mode in field order: every field, or only those
/// that differ from their defaults.
struct Items {
    all: bool,
    items: Vec<String>,
}

impl Items {
    fn push(&mut self, key: &str, value: impl ToString, default: impl ToString) {
        let (value, default) = (value.to_string(), default.to_string());
        if self.all || value != default {
            self.items.push(format!("{key}={value}"));
        }
    }

    fn common(&mut self, common: &ModularCommon) {
        let defaults = ModularCommon::default();
        self.push("threads", common.threads, defaults.threads);
        self.push(
            "seed",
            format!("{:#x}", common.seed),
            format!("{:#x}", defaults.seed),
        );
        self.push(
            "verification_primes",
            common.verification_primes,
            defaults.verification_primes,
        );
        self.push("max_primes", common.max_primes, defaults.max_primes);
        self.push(
            "cross_check_exact",
            common.cross_check_exact,
            defaults.cross_check_exact,
        );
        // Schedule-only bounds: printed when set, also in the alternate form
        // (whose full text predates them).
        if common.replay_points != defaults.replay_points {
            self.items
                .push(format!("replay_points={}", common.replay_points));
        }
        if common.replay_memory_mb != defaults.replay_memory_mb {
            self.items
                .push(format!("replay_memory_mb={}", common.replay_memory_mb));
        }
    }

    fn of(arithmetic: &OrderedWeightArithmetic, all: bool) -> Vec<String> {
        let mut items = Self { all, items: vec![] };
        match arithmetic {
            OrderedWeightArithmetic::Exact => {}
            OrderedWeightArithmetic::ModularSampled(common, sampled) => {
                let defaults = SampledOptions::default();
                items.common(common);
                items.push("batch_points", sampled.batch_points, defaults.batch_points);
                items.push(
                    "verification_points",
                    sampled.verification_points,
                    defaults.verification_points,
                );
                items.push(
                    "max_points_per_prime",
                    sampled.max_points_per_prime,
                    defaults.max_points_per_prime,
                );
            }
            OrderedWeightArithmetic::ModularPolynomial(common, polynomial) => {
                let defaults = PolynomialOptions::default();
                items.common(common);
                items.push("lanes", polynomial.lanes, defaults.lanes);
                items.push(
                    "denominators",
                    polynomial.denominators.name(),
                    defaults.denominators.name(),
                );
                items.push("max_degree", polynomial.max_degree, defaults.max_degree);
            }
            OrderedWeightArithmetic::Tadic(common, tadic) => {
                let defaults = TadicOptions::default();
                let check = |order: Option<i32>| order.map_or("none".to_owned(), |o| o.to_string());
                items.common(common);
                items.push("d0", tadic.d0, defaults.d0);
                items.push("order", tadic.order, defaults.order);
                items.push("primes", tadic.primes, defaults.primes);
                items.push("check_points", tadic.check_points, defaults.check_points);
                items.push(
                    "erasure_check_order",
                    check(tadic.erasure_check_order),
                    check(defaults.erasure_check_order),
                );
                items.push("max_length", tadic.max_length, defaults.max_length);
            }
        }
        items.items
    }
}

impl fmt::Display for OrderedWeightArithmetic {
    /// Canonical text: non-default options only, or every option with `{:#}`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())?;
        let items = Items::of(self, f.alternate());
        if !items.is_empty() {
            write!(f, ":{}", items.join(","))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> OrderedWeightArithmetic {
        text.parse().unwrap()
    }

    #[test]
    fn defaults_are_exact_and_single_threaded() {
        assert_eq!(
            OrderedWeightArithmetic::default(),
            OrderedWeightArithmetic::Exact
        );
        assert_eq!(OrderedWeightArithmetic::default().threads(), 1);
        let common = ModularCommon::default();
        assert_eq!(
            (
                common.threads,
                common.verification_primes,
                common.max_primes,
                common.cross_check_exact
            ),
            (1, 1, 256, false)
        );
        let sampled = SampledOptions::default();
        assert_eq!(
            (
                sampled.batch_points,
                sampled.verification_points,
                sampled.max_points_per_prime
            ),
            (128, 2, 65536)
        );
        let polynomial = PolynomialOptions::default();
        assert_eq!(polynomial.denominators, PolynomialDenominators::Factorized);
        for arithmetic in [
            OrderedWeightArithmetic::Exact,
            OrderedWeightArithmetic::modular_sampled(),
            OrderedWeightArithmetic::modular_polynomial(),
        ] {
            arithmetic.validate().unwrap();
        }
    }

    #[test]
    fn canonical_text_round_trips() {
        assert_eq!(parse("exact"), OrderedWeightArithmetic::Exact);
        assert_eq!(parse(" Exact "), OrderedWeightArithmetic::Exact);
        assert_eq!(
            parse("modular_sampled"),
            OrderedWeightArithmetic::modular_sampled()
        );
        assert_eq!(parse("modular"), OrderedWeightArithmetic::modular_sampled());
        assert_eq!(
            parse("modular_polynomial"),
            OrderedWeightArithmetic::modular_polynomial()
        );
        let sampled = parse(
            "modular_sampled:threads=4,seed=0x2a,verification_primes=2,max_primes=40,\
             cross_check_exact=true,batch_points=16,verification_points=3,max_points_per_prime=4096,\
             replay_points=96,replay_memory_mb=2048",
        );
        assert_eq!(
            sampled,
            OrderedWeightArithmetic::ModularSampled(
                ModularCommon {
                    threads: 4,
                    seed: 42,
                    verification_primes: 2,
                    max_primes: 40,
                    cross_check_exact: true,
                    replay_points: 96,
                    replay_memory_mb: 2048,
                },
                SampledOptions {
                    batch_points: 16,
                    verification_points: 3,
                    max_points_per_prime: 4096,
                }
            )
        );
        let polynomial =
            parse("modular_polynomial:lanes=8,denominators=dense,max_degree=900,seed=7");
        assert_eq!(
            polynomial,
            OrderedWeightArithmetic::ModularPolynomial(
                ModularCommon {
                    seed: 7,
                    ..Default::default()
                },
                PolynomialOptions {
                    lanes: 8,
                    denominators: PolynomialDenominators::Dense,
                    max_degree: 900,
                }
            )
        );
        for arithmetic in [
            OrderedWeightArithmetic::Exact,
            OrderedWeightArithmetic::modular_sampled(),
            OrderedWeightArithmetic::modular_polynomial(),
            sampled,
            polynomial,
        ] {
            assert_eq!(parse(&arithmetic.to_string()), arithmetic);
            assert_eq!(parse(&format!("{arithmetic:#}")), arithmetic);
        }
        assert_eq!(OrderedWeightArithmetic::Exact.to_string(), "exact");
        assert_eq!(
            OrderedWeightArithmetic::modular_sampled().to_string(),
            "modular_sampled"
        );
        assert_eq!(
            parse("modular:threads=4,cross_check=1").to_string(),
            "modular_sampled:threads=4,cross_check_exact=true"
        );
        assert_eq!(
            format!("{:#}", OrderedWeightArithmetic::modular_sampled()),
            "modular_sampled:threads=1,seed=0x6f72646572656421,verification_primes=1,\
             max_primes=256,cross_check_exact=false,batch_points=128,verification_points=2,\
             max_points_per_prime=65536"
        );
        assert_eq!(
            parse("modular_sampled:threads=3").with_threads(9),
            parse("modular_sampled:threads=9")
        );
        assert_eq!(
            OrderedWeightArithmetic::Exact.with_threads(9),
            OrderedWeightArithmetic::Exact
        );
    }

    #[test]
    fn tadic_text_round_trips() {
        assert_eq!(
            parse("tadic"),
            OrderedWeightArithmetic::Tadic(ModularCommon::default(), TadicOptions::default())
        );
        let tadic = parse(
            "tadic:d0=-3,order=0,primes=3,check_points=4,erasure_check_order=2,max_length=99,threads=2",
        );
        assert_eq!(
            tadic,
            OrderedWeightArithmetic::Tadic(
                ModularCommon {
                    threads: 2,
                    ..Default::default()
                },
                TadicOptions {
                    d0: -3,
                    order: 0,
                    primes: 3,
                    check_points: 4,
                    erasure_check_order: Some(2),
                    max_length: 99,
                }
            )
        );
        for arithmetic in [tadic, parse("tadic:erasure_check_order=none")] {
            assert_eq!(parse(&arithmetic.to_string()), arithmetic);
            assert_eq!(parse(&format!("{arithmetic:#}")), arithmetic);
        }
        assert_eq!(tadic.name(), "tadic");
        assert_eq!(tadic.threads(), 2);
        for (text, reason) in [
            ("tadic:primes=0", "primes must be positive"),
            ("tadic:order=99999", "must be in"),
            ("tadic:lanes=2", "unknown tadic option"),
        ] {
            let error = text
                .parse::<OrderedWeightArithmetic>()
                .expect_err(text)
                .to_string();
            assert!(error.contains(reason), "{text}: {error}");
        }
    }

    #[test]
    fn historical_modular_spellings_are_accepted() {
        assert_eq!(
            parse("modular:threads=16,batch=32,checks=3,max_points=1000,cross_check=0,seed=5"),
            OrderedWeightArithmetic::ModularSampled(
                ModularCommon {
                    threads: 16,
                    seed: 5,
                    ..Default::default()
                },
                SampledOptions {
                    batch_points: 32,
                    verification_points: 3,
                    max_points_per_prime: 1000,
                }
            )
        );
    }

    #[test]
    fn invalid_text_is_rejected_with_a_reason() {
        for (text, reason) in [
            ("fast", "unknown mode"),
            ("exact:threads=2", "exact takes no options"),
            ("modular_sampled:threads", "expected key=value"),
            ("modular_sampled:lanes=2", "unknown modular_sampled option"),
            (
                "modular_polynomial:batch_points=2",
                "unknown modular_polynomial option",
            ),
            ("modular_sampled:threads=0", "threads must be in"),
            ("modular_sampled:threads=x", "threads=x"),
            ("modular_sampled:threads=2,threads=3", "given twice"),
            (
                "modular_sampled:cross_check_exact=maybe",
                "expected true or false",
            ),
            (
                "modular_sampled:max_primes=2",
                "max_primes must be at least",
            ),
            ("modular_sampled:batch_points=0", "batch_points"),
            (
                "modular_polynomial:denominators=sparse",
                "expected factorized or dense",
            ),
            ("modular_polynomial:lanes=0", "lanes"),
        ] {
            let error = text
                .parse::<OrderedWeightArithmetic>()
                .expect_err(text)
                .to_string();
            assert!(error.contains(reason), "{text}: {error}");
        }
    }

    /// A request's own replay bounds are the ones in force, whatever the
    /// process default from the environment is.
    #[test]
    fn a_request_s_own_replay_bounds_win_over_the_process_default() {
        let common = ModularCommon {
            replay_points: 7,
            replay_memory_mb: 9,
            ..ModularCommon::default()
        };
        assert_eq!(common.replay_bounds(), Ok((7, 9)));
        assert_eq!(common.replay_points_bound(1 << 20), Ok(Some(7)));
    }

    /// The process default of the replay bound: unset, empty and 0 mean no
    /// bound, numbers are taken (GiB may be fractional), anything else is
    /// refused with a message naming the variable (SF-3 of the candidate-1
    /// review: "48G" ran without a bound).
    #[test]
    fn a_bad_replay_environment_value_is_refused() {
        assert_eq!(parse_replay_environment(None, None), Ok((0, 0)));
        assert_eq!(parse_replay_environment(Some(""), Some(" ")), Ok((0, 0)));
        assert_eq!(parse_replay_environment(Some("0"), Some("0")), Ok((0, 0)));
        assert_eq!(
            parse_replay_environment(Some("12"), Some("48")),
            Ok((12, 48 * 1024))
        );
        assert_eq!(parse_replay_environment(None, Some("0.5")), Ok((0, 512)));
        for (points, memory, name) in [
            (None, Some("48G"), "RUSTRED_REPLAY_MEMORY_GB"),
            (None, Some("-1"), "RUSTRED_REPLAY_MEMORY_GB"),
            (None, Some("inf"), "RUSTRED_REPLAY_MEMORY_GB"),
            (None, Some("NaN"), "RUSTRED_REPLAY_MEMORY_GB"),
            (Some("ten"), None, "RUSTRED_REPLAY_POINTS"),
            (Some("-3"), None, "RUSTRED_REPLAY_POINTS"),
            (Some("4.5"), None, "RUSTRED_REPLAY_POINTS"),
        ] {
            let refused = parse_replay_environment(points, memory).expect_err(name);
            assert!(refused.contains(name), "{refused}");
        }
    }

    /// The replay's points-in-flight bound: none by default, the smaller of
    /// the two when both are set, at least one point, and printed only when
    /// set (the alternate form's full text is unchanged).
    #[test]
    fn replay_bounds_convert_memory_into_points() {
        let common = ModularCommon::default();
        assert_eq!(common.replay_points_bound(8).unwrap(), None);
        let points = ModularCommon {
            replay_points: 40,
            ..common
        };
        assert_eq!(points.replay_points_bound(8).unwrap(), Some(40));
        // 1 GiB at 4 MiB per point: 256 points.
        let memory = ModularCommon {
            replay_memory_mb: 1024,
            ..common
        };
        assert_eq!(memory.replay_points_bound(4 << 20).unwrap(), Some(256));
        assert_eq!(memory.replay_points_bound(3 << 30).unwrap(), Some(1));
        let both = ModularCommon {
            replay_points: 100,
            replay_memory_mb: 1024,
            ..common
        };
        assert_eq!(both.replay_points_bound(4 << 20).unwrap(), Some(100));
        assert_eq!(both.replay_points_bound(16 << 20).unwrap(), Some(64));
        let arithmetic = OrderedWeightArithmetic::ModularSampled(both, SampledOptions::default());
        assert_eq!(
            arithmetic.to_string(),
            "modular_sampled:replay_points=100,replay_memory_mb=1024"
        );
        assert_eq!(parse(&format!("{arithmetic:#}")), arithmetic);
        assert!(!format!("{:#}", OrderedWeightArithmetic::modular_sampled()).contains("replay_"));
    }
}
