//! T6 batch 2: exact reductions from truncated series at one point per prime
//! (opt-in, [`ExactOptions::series`]; without it nothing here runs).
//!
//! The plan is the plan of the scalar reduction (same terminals, relations, null
//! rows and files). Per prime `p`:
//!
//! 1. one scalar value at a random `d1` (the check of this prime, and the number of
//!    relations that eliminate a terminal at a scalar point);
//! 2. at a random `d0 != d1` the demands are expanded into truncated series in
//!    `t = d - d0` (every coefficient `n(d)/m(d)`, Taylor-shifted and divided modulo
//!    `t^N`), and ONE series sweep of the demands and of the relations (`again`,
//!    raised sets, null rows; every sector solved once at `d0`) gives the coefficients
//!    on the plan's terminals as series ([`super::TerminalBasis::express_series`], with
//!    the null rows' surplus checked at every order);
//! 3. every coefficient's Padé approximant (extended Euclid on `t^N` and the series;
//!    the step with the largest quotient) is its image modulo `p`; it is accepted when
//!    it leaves at least `surplus` orders unused. The first prime doubles `N` until
//!    every coefficient is accepted; later primes take the largest degree of the open
//!    coefficients plus the surplus;
//! 4. the images, shifted back to `d`, must give the scalar value at `d1`.
//!
//! The images are lifted to Q by the CRT and the Wang / MQRR race of the scalar
//! reconstruction ([`Lift`], accepted when stable over two primes), and the
//! functions are verified against a scalar value at a fresh prime, as the scalar
//! reconstruction does (FireFly Alg. 3).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use symbolica::domains::finite_field::{FiniteFieldCore, ToFiniteField, Zp64};
use symbolica::domains::{Field, RingOps};
use symbolica::prelude::Ring;

use crate::algebra::reconstruct::poly::{from_u64, horner, normalise};
use crate::algebra::reconstruct::{Lift, LiftStatus, PrimeBlackBox, RationalFunction, Zp};
use crate::algebra::{Coefficient, CoefficientPolynomial};

use super::super::super::SolverError;
use super::super::point::SweepPoint;
use super::super::structure::REFUSED;
use super::super::sweep::{Demand, SweepFault};
use super::super::value::{SeriesValueFault, SweepFunction, SweepFunctionAtPrime};
use super::{
    Directory, ExactOptions, ExactPlan, ExactReduction, ExactReport, ExactRequest, Tally,
    coefficient_of, function, on_this_thread, plan_in,
};

/// Options of a reduction from series ([`ExactOptions::series`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExactSeriesOptions {
    /// Orders of the first series of the first prime; doubled until every
    /// coefficient's Padé approximant has the surplus.
    pub first_orders: usize,
    /// Orders that an accepted Padé approximant leaves unused (its numerator and
    /// denominator degrees plus one, plus this, are at most the orders).
    pub surplus: usize,
    /// Most orders of one series.
    pub max_orders: usize,
    /// Block width of the pushes of the series sweeps.
    pub block: usize,
    /// Points `d0` (and `d1`) tried per prime before the prime is given up.
    pub attempts: usize,
    /// Test hook: a fault that a check must see.
    #[doc(hidden)]
    pub fault: Option<SeriesFault>,
    /// Test hook: the first points `d0` of every prime.
    #[doc(hidden)]
    pub forced_points: Vec<u64>,
}

impl Default for ExactSeriesOptions {
    fn default() -> Self {
        Self {
            first_orders: 64,
            surplus: 8,
            max_orders: 1 << 14,
            block: 8,
            attempts: 8,
            fault: None,
            forced_points: Vec::new(),
        }
    }
}

/// A fault of a test.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeriesFault {
    /// The first null row of every sector of the series sweep of the demands is
    /// wrong by one ([`SweepFault::ChangedNullRow`]).
    ChangedNullRow,
    /// Order 1 of the first relation of every series is wrong by one
    /// ([`SeriesValueFault::ChangedRelation`]).
    ChangedRelation,
    /// Order 1 of the first coefficient of every series is wrong by one.
    ChangedSeries,
    /// A coefficient of the first lifted function is wrong by one.
    ChangedFunction,
}

/// What the series of one prime did.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SeriesPrimeReport {
    pub prime: u64,
    /// Orders of the series whose images were taken.
    pub orders: usize,
    /// Series sweeps of this prime (more than one when the orders were too few).
    pub sweeps: usize,
    /// Points refused (a pole of the demands, a refused replay, a special point).
    pub refused: usize,
    /// Why (the first few).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    /// Coefficients open at the start of the prime, accepted after it.
    pub open: usize,
    pub accepted: usize,
    /// Largest `numerator degree + denominator degree + 1` of the open coefficients.
    pub needed: usize,
    /// Relations that eliminate a terminal; relations checked at every order.
    pub relations: usize,
    pub checks: usize,
    /// Sector seconds of the series sweeps (demands and relations) and of the check value.
    pub series_seconds: f64,
    pub check_seconds: f64,
    /// Wall seconds of the prime.
    pub wall_seconds: f64,
}

/// What a reduction from series did ([`ExactReport::series`]).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct SeriesExactReport {
    pub primes: Vec<SeriesPrimeReport>,
    /// Series sweeps and the orders of all of them.
    pub sweeps: usize,
    pub orders: usize,
    pub surplus: usize,
    /// Scalar values: the checks of the primes and the verification.
    pub check_values: usize,
    pub verification_values: usize,
}

/// A Padé approximant of a series in `t`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Pade {
    pub(super) numerator: Vec<u64>,
    pub(super) denominator: Vec<u64>,
    /// Orders of the series that the approximant leaves unused.
    pub(super) surplus: usize,
    /// The denominator vanishes at `t = 0`: the point is a pole of the function
    /// (the approximant is not normalised then).
    pub(super) pole: bool,
}

impl Pade {
    /// Orders it needs: numerator and denominator degrees plus one.
    pub(super) fn needed(&self) -> usize {
        self.numerator.len() + self.denominator.len() - 1
    }
}

fn mul(a: u64, b: u64, prime: u64) -> u64 {
    (u128::from(a) * u128::from(b) % u128::from(prime)) as u64
}

fn sub(a: u64, b: u64, prime: u64) -> u64 {
    if a >= b { a - b } else { a + (prime - b) }
}

fn inverse(value: u64, prime: u64) -> u64 {
    let (mut base, mut exponent, mut result) = (value % prime, prime - 2, 1u64);
    while exponent > 0 {
        if exponent & 1 == 1 {
            result = mul(result, base, prime);
        }
        base = mul(base, base, prime);
        exponent >>= 1;
    }
    result
}

/// The check of one coefficient's image (in `d`, normalised) at the prime's scalar
/// point `d1`, whose scalar value `value` is finite. `normalise` has cancelled the
/// common factors, so a denominator that vanishes at `d1` is a pole that the
/// coefficient does not have: refused like a wrong value, never skipped.
fn check_image_at(
    field: &Zp64,
    numerator: &[Zp],
    denominator: &[Zp],
    d1: u64,
    value: u64,
    index: usize,
    prime: u64,
) -> Result<(), SolverError> {
    let x = field.to_element(d1);
    let Some(inverse) = field.try_inv(&horner(field, denominator, &x)) else {
        return Err(SolverError::Certification(format!(
            "the series of coefficient {index} has a pole at the scalar point d1 = {d1} of the prime {prime}, where its scalar value is finite (d0-series check)"
        )));
    };
    let predicted = field.mul(&horner(field, numerator, &x), &inverse);
    if field.from_element(&predicted) != value {
        return Err(SolverError::Certification(format!(
            "the series of coefficient {index} does not give the scalar value at a second point of the prime {prime} (d0-series check)"
        )));
    }
    Ok(())
}

fn trim(polynomial: &mut Vec<u64>) {
    while polynomial.len() > 1 && polynomial.last() == Some(&0) {
        polynomial.pop();
    }
}

fn is_zero(polynomial: &[u64]) -> bool {
    polynomial.iter().all(|&value| value == 0)
}

/// `a - q b` for dense polynomials (low to high).
fn sub_product(a: &[u64], q: &[u64], b: &[u64], prime: u64) -> Vec<u64> {
    let mut out = a.to_vec();
    out.resize(a.len().max(q.len() + b.len() - 1), 0);
    for (i, &x) in q.iter().enumerate() {
        if x == 0 {
            continue;
        }
        for (j, &y) in b.iter().enumerate() {
            out[i + j] = sub(out[i + j], mul(x, y, prime), prime);
        }
    }
    trim(&mut out);
    out
}

/// Quotient and remainder of dense polynomials (`b` nonzero, trimmed).
fn div_rem(a: &[u64], b: &[u64], prime: u64) -> (Vec<u64>, Vec<u64>) {
    let mut remainder = a.to_vec();
    trim(&mut remainder);
    let degree = b.len() - 1;
    let lead = inverse(b[degree], prime);
    if remainder.len() < b.len() || is_zero(&remainder) {
        return (vec![0], remainder);
    }
    let mut quotient = vec![0u64; remainder.len() - degree];
    for position in (0..quotient.len()).rev() {
        let factor = mul(remainder[position + degree], lead, prime);
        quotient[position] = factor;
        if factor != 0 {
            for (j, &y) in b.iter().enumerate() {
                remainder[position + j] =
                    sub(remainder[position + j], mul(factor, y, prime), prime);
            }
        }
    }
    remainder.truncate(degree.max(1));
    trim(&mut remainder);
    trim(&mut quotient);
    (quotient, remainder)
}

/// The Padé approximant `a / b` of a series modulo `t^N` (`N` its length) with the
/// most unused orders: the extended Euclidean algorithm on `t^N` and the series,
/// where the pair `(r_i, u_i)` (`u_i f = r_i mod t^N`) leaves `deg q_i - 1` orders
/// unused, `q_i` the quotient that follows it. `None` when that approximant is not
/// unique (two quotients of the largest degree); [`Pade::pole`] when its
/// denominator vanishes at `t = 0` after the common powers of `t` are removed.
pub(super) fn pade(series: &[u64], prime: u64) -> Option<Pade> {
    let orders = series.len();
    let mut f: Vec<u64> = series.iter().map(|&value| value % prime).collect();
    trim(&mut f);
    if orders == 0 {
        return None;
    }
    if is_zero(&f) {
        return Some(Pade {
            numerator: vec![0],
            denominator: vec![1],
            surplus: orders - 1,
            pole: false,
        });
    }
    let mut r0 = vec![0u64; orders + 1];
    r0[orders] = 1;
    let (mut r1, mut u0, mut u1) = (f, vec![0u64], vec![1u64]);
    let mut best: Option<(usize, Vec<u64>, Vec<u64>)> = None;
    let mut tie = false;
    loop {
        let quality = (r0.len() - 1) - (r1.len() - 1);
        match &best {
            Some((top, _, _)) if quality < *top => {}
            Some((top, _, _)) if quality == *top => tie = true,
            _ => {
                best = Some((quality, r1.clone(), u1.clone()));
                tie = false;
            }
        }
        if r1.len() == 1 {
            break;
        }
        let (q, r2) = div_rem(&r0, &r1, prime);
        let u2 = sub_product(&u0, &q, &u1, prime);
        if is_zero(&r2) {
            break;
        }
        (r0, r1, u0, u1) = (r1, r2, u1, u2);
    }
    let (quality, mut numerator, mut denominator) = best?;
    if tie || quality == 0 {
        return None;
    }
    // Common powers of t.
    while denominator.len() > 1 && denominator[0] == 0 && numerator[0] == 0 {
        denominator.remove(0);
        if numerator.len() > 1 {
            numerator.remove(0);
        }
    }
    if denominator[0] == 0 {
        return Some(Pade {
            numerator,
            denominator,
            surplus: quality - 1,
            pole: true,
        });
    }
    // Denominator one at t = 0.
    let scale = inverse(denominator[0], prime);
    let normal = |polynomial: Vec<u64>| -> Vec<u64> {
        polynomial
            .into_iter()
            .map(|value| mul(value, scale, prime))
            .collect()
    };
    Some(Pade {
        numerator: normal(numerator),
        denominator: normal(denominator),
        surplus: quality - 1,
        pole: false,
    })
}

/// `p(t)` as a polynomial in `d = t + d0`: `p(d - d0)`.
pub(super) fn to_dimension(polynomial: &[u64], d0: u64, prime: u64) -> Vec<u64> {
    let shift = sub(0, d0 % prime, prime);
    let mut out = vec![0u64];
    for &coefficient in polynomial.iter().rev() {
        // out = out * (d + shift) + coefficient
        let mut next = vec![0u64; out.len() + 1];
        for (i, &value) in out.iter().enumerate() {
            next[i + 1] = (next[i + 1] + value) % prime;
            next[i] = (next[i] + mul(value, shift, prime)) % prime;
        }
        next[0] = (next[0] + coefficient) % prime;
        out = next;
    }
    trim(&mut out);
    out
}

/// `p(d0 + t)` modulo `t^orders` for `p` in `d`.
fn at_shift(polynomial: &[u64], d0: u64, orders: usize, prime: u64) -> Vec<u64> {
    let mut out = vec![0u64; orders.max(1)];
    let mut length = 1usize;
    for &coefficient in polynomial.iter().rev() {
        // out = out * (t + d0) + coefficient, truncated.
        let top = (length + 1).min(orders);
        for i in (0..top).rev() {
            let mut value = mul(out[i], d0, prime);
            if i > 0 {
                value = (value + out[i - 1]) % prime;
            }
            out[i] = value;
        }
        out[0] = (out[0] + coefficient) % prime;
        length = top;
    }
    out.truncate(orders);
    out
}

/// A coefficient polynomial of the family modulo the prime, dense in its only
/// variable (the dimension).
fn univariate(polynomial: &CoefficientPolynomial, field: &Zp64) -> Result<Vec<u64>, SolverError> {
    let mut out = vec![0u64];
    for term in polynomial {
        if term.exponents.iter().skip(1).any(|&exponent| exponent != 0) {
            return Err(SolverError::InvalidInput(
                "a series needs coefficients of the dimension alone".into(),
            ));
        }
        let degree = term.exponents.first().copied().unwrap_or(0) as usize;
        if out.len() <= degree {
            out.resize(degree + 1, 0);
        }
        let value = field.from_element(&term.coefficient.to_finite_field(field));
        out[degree] = (out[degree] + value) % field.get_prime();
    }
    Ok(out)
}

/// The Taylor series of a coefficient at `d0` modulo `t^orders`; `None` at a pole.
pub(super) fn coefficient_series(
    coefficient: &Coefficient,
    prime: u64,
    d0: u64,
    orders: usize,
) -> Result<Option<Vec<u64>>, SolverError> {
    let field = Zp64::new(prime);
    let numerator = at_shift(
        &univariate(&coefficient.numerator, &field)?,
        d0,
        orders,
        prime,
    );
    let denominator = at_shift(
        &univariate(&coefficient.denominator, &field)?,
        d0,
        orders,
        prime,
    );
    if denominator[0] == 0 {
        return Ok(None);
    }
    // numerator / denominator modulo t^orders.
    let lead = inverse(denominator[0], prime);
    let mut out = vec![0u64; orders];
    for k in 0..orders {
        let mut value = numerator[k];
        for j in 1..=k.min(denominator.len() - 1) {
            value = sub(value, mul(denominator[j], out[k - j], prime), prime);
        }
        out[k] = mul(value, lead, prime);
    }
    Ok(Some(out))
}

/// The sums at a point as series of `orders` orders (right-hand side `m * orders + k`
/// is order `k` of sum `m`); `None` at a pole of a coefficient.
pub(super) fn demands_series_at(
    sums: &[BTreeMap<Vec<i16>, Coefficient>],
    point: &SweepPoint,
    orders: usize,
) -> Result<Option<Vec<Demand>>, SolverError> {
    let prime = point.prime();
    let d0 = point.arith().to_u64(point.dimension());
    let mut demands = vec![Demand::new(); sums.len() * orders];
    for (index, sum) in sums.iter().enumerate() {
        for (powers, coefficient) in sum {
            let Some(series) = coefficient_series(coefficient, prime, d0, orders)? else {
                return Ok(None);
            };
            for (order, value) in series.into_iter().enumerate() {
                if value != 0 {
                    demands[index * orders + order].push((powers.clone(), value));
                }
            }
        }
    }
    Ok(Some(demands))
}

/// Reduce with series ([`super::reduce_exact`] with [`ExactOptions::series`]).
pub(super) fn reduce_exact_series(
    request: &ExactRequest,
    options: &ExactOptions,
    series: &ExactSeriesOptions,
) -> Result<ExactReduction, SolverError> {
    if series.first_orders == 0
        || series.block == 0
        || series.attempts == 0
        || series.max_orders < series.first_orders
    {
        return Err(SolverError::InvalidInput(
            "series options: orders, block width and attempts must be positive, the most orders at least the first"
                .into(),
        ));
    }
    let directory = Directory::new(options)?;
    let started = Instant::now();
    let plan = plan_in(request, options, &directory.path)?;
    let tally = Arc::new(Tally::default());
    if plan.terminals.is_empty() {
        return Ok(ExactReduction {
            digest: plan.request.clone(),
            terminals: Vec::new(),
            coefficients: vec![Vec::new(); plan.sums],
            report: ExactReport::default(),
        });
    }
    let sums = request.merged()?;
    let function = function(request, &plan, options, &directory.path, &tally)?.with_series(
        Arc::new(move |point: &SweepPoint, orders: usize| demands_series_at(&sums, point, orders)),
    );
    let outcome = on_this_thread(options, || run(&function, &plan, options, series, &tally))?;
    if let Some(error) = function.error() {
        return Err(SolverError::Certification(format!(
            "a value failed: {error}"
        )));
    }
    let (functions, run, series_seconds) = outcome?;
    let context = request.family.coefficient_context();
    let coefficients: Vec<Vec<Coefficient>> = functions
        .chunks(plan.terminals.len().max(1))
        .map(|row| {
            row.iter()
                .map(|function| coefficient_of(function, context, 0))
                .collect()
        })
        .collect();
    let (mut numerator, mut denominator) = (0, 0);
    for function in &functions {
        let (n, d) = function.degrees();
        numerator = numerator.max(n);
        denominator = denominator.max(d);
    }
    let scalar = tally.values.load(Ordering::Relaxed) as usize;
    let Run {
        verification_primes: verification,
        series: series_report,
    } = run;
    let primes: Vec<u64> = series_report
        .primes
        .iter()
        .map(|prime| prime.prime)
        .collect();
    Ok(ExactReduction {
        digest: plan.request.clone(),
        terminals: plan.keys.clone(),
        coefficients,
        report: ExactReport {
            // The series sweeps are values without a certificate.
            values: scalar + series_report.sweeps,
            computed: scalar + series_report.sweeps,
            primes,
            verification_primes: verification,
            max_numerator_degree: numerator,
            max_denominator_degree: denominator,
            relations: plan.relations,
            raw_terminals: plan.raw_terminals,
            certified: tally.certified.load(Ordering::Relaxed) as usize,
            larger_boxes: tally.larger.load(Ordering::Relaxed),
            core_seconds: tally.seconds() + series_seconds,
            wall_seconds: started.elapsed().as_secs_f64(),
            series: Some(series_report),
        },
    })
}

/// What [`run`] gives before the report is made.
struct Run {
    verification_primes: Vec<u64>,
    series: SeriesExactReport,
}

fn refused(error: &SolverError) -> bool {
    matches!(error, SolverError::Certification(message) if message.starts_with(REFUSED))
}

/// The scalar value at a random point of the prime: `(d1, values, relations)`.
fn check_value(
    at: &SweepFunctionAtPrime,
    random: &mut impl Rng,
    attempts: usize,
    tally: &Tally,
    certified: bool,
    refused_points: &mut usize,
) -> Result<(u64, Vec<u64>, usize, f64), SolverError> {
    let prime = at.prime();
    for _ in 0..attempts {
        let x = random.random_range(1 << 20..prime);
        match at.values(&[x])?.pop().flatten() {
            None => *refused_points += 1,
            Some(Err(error)) if refused(&error) => *refused_points += 1,
            Some(Err(error)) => return Err(error),
            Some(Ok(value)) => {
                let seconds = value.sweep.processor_seconds + value.relations.processor_seconds;
                tally.add((prime, x), seconds, certified && value.sweep.telescoped);
                return Ok((
                    x,
                    value.expressed.coefficients.concat(),
                    value.expressed.relations,
                    seconds,
                ));
            }
        }
    }
    Err(SolverError::Certification(format!(
        "no scalar value at {attempts} points of the prime {prime}"
    )))
}

#[allow(clippy::type_complexity)]
fn run(
    function: &SweepFunction,
    plan: &ExactPlan,
    options: &ExactOptions,
    series: &ExactSeriesOptions,
    tally: &Tally,
) -> Result<(Vec<RationalFunction>, Run, f64), SolverError> {
    use crate::algebra::reconstruct::BlackBox;
    let outputs = plan.outputs();
    let mut lifts = vec![Lift::carrying(); outputs];
    let mut done = vec![false; outputs];
    let mut known: Option<usize> = None;
    let mut seen = std::collections::HashSet::new();
    let mut primes = plan.primes.iter().copied().filter(move |&p| seen.insert(p));
    let mut used = 0usize;
    let mut report = SeriesExactReport {
        surplus: series.surplus,
        ..SeriesExactReport::default()
    };
    let mut series_seconds = 0.0;
    let fault = match series.fault {
        Some(SeriesFault::ChangedNullRow) => {
            Some(SeriesValueFault::Sweep(SweepFault::ChangedNullRow))
        }
        Some(SeriesFault::ChangedRelation) => Some(SeriesValueFault::ChangedRelation),
        _ => None,
    };
    while done.contains(&false) {
        let open = done.iter().filter(|&&done| !done).count();
        if used >= options.max_primes {
            return Err(SolverError::Certification(format!(
                "{open} functions not reconstructed within {used} primes (series)"
            )));
        }
        let Some(prime) = primes.next() else {
            return Err(SolverError::Certification(format!(
                "{open} functions not reconstructed: no prime left (series)"
            )));
        };
        let prime_started = Instant::now();
        let Some(at) = function.at_prime(prime) else {
            if let Some(error) = function.error() {
                return Err(SolverError::Certification(error));
            }
            continue;
        };
        used += 1;
        let field = Zp64::new(prime);
        let mut random =
            rand::rngs::StdRng::seed_from_u64(plan.seed ^ prime.rotate_left(17) ^ 0x7365_7269_6573);
        let mut record = SeriesPrimeReport {
            prime,
            open,
            ..SeriesPrimeReport::default()
        };
        let (d1, check, expected, check_seconds) = check_value(
            &at,
            &mut random,
            series.attempts,
            tally,
            options.certificate.is_some(),
            &mut record.refused,
        )?;
        record.check_seconds = check_seconds;
        report.check_values += 1;
        let mut orders = known.map_or(series.first_orders, |needed| needed + series.surplus);
        let mut forced = series.forced_points.iter().copied();
        let mut attempts = 0usize;
        let (d0, approximants) = loop {
            if attempts >= series.attempts {
                return Err(SolverError::Certification(format!(
                    "no series at {attempts} points of the prime {prime}"
                )));
            }
            let d0 = forced
                .next()
                .unwrap_or_else(|| random.random_range(1 << 20..prime));
            if d0 % prime == d1 {
                attempts += 1;
                record.refused += 1;
                continue;
            }
            let mut refuse = |record: &mut SeriesPrimeReport, reason: String| {
                attempts += 1;
                record.refused += 1;
                if record.reasons.len() < 8 {
                    record.reasons.push(reason);
                }
            };
            let value = match at.series(d0, orders, series.block, Some(expected), fault) {
                Ok(Some(value)) => value,
                Ok(None) => {
                    refuse(&mut record, format!("d0 = {d0}: a pole of the demands"));
                    continue;
                }
                Err(error) if refused(&error) => {
                    refuse(&mut record, format!("d0 = {d0}: {error}"));
                    continue;
                }
                Err(error) => return Err(error),
            };
            record.sweeps += 1;
            report.sweeps += 1;
            report.orders += orders;
            let seconds = value.sweep.processor_seconds + value.relations.processor_seconds;
            record.series_seconds += seconds;
            series_seconds += seconds;
            record.relations = value.expressed.relations;
            record.checks = value.expressed.checks;
            let mut flat: Vec<Vec<u64>> = value.expressed.coefficients.concat();
            if series.fault == Some(SeriesFault::ChangedSeries)
                && let Some(first) = flat.first_mut()
                && first.len() > 1
            {
                first[1] = (first[1] + 1) % prime;
            }
            let approximants: Vec<Option<Pade>> = flat
                .iter()
                .zip(&done)
                .map(|(coefficient, &done)| {
                    if done {
                        return None;
                    }
                    pade(coefficient, prime).filter(|pade| pade.surplus >= series.surplus)
                })
                .collect();
            // A pole of a coefficient at d0: another point.
            if approximants.iter().flatten().any(|pade| pade.pole) {
                refuse(&mut record, format!("d0 = {d0}: a pole of a coefficient"));
                continue;
            }
            let complete = approximants
                .iter()
                .zip(&done)
                .all(|(pade, &done)| done || pade.is_some());
            if complete {
                record.orders = orders;
                break (d0, approximants);
            }
            if orders >= series.max_orders {
                return Err(SolverError::Certification(format!(
                    "{} coefficients have no Padé approximant with {} unused orders at {orders} orders (prime {prime})",
                    approximants
                        .iter()
                        .zip(&done)
                        .filter(|(pade, done)| !**done && pade.is_none())
                        .count(),
                    series.surplus
                )));
            }
            orders = (2 * orders).min(series.max_orders);
        };
        // Images in d, checked at d1, lifted.
        let mut needed = 0usize;
        let mut still_open = 0usize;
        for (index, pade) in approximants.into_iter().enumerate() {
            let Some(pade) = pade else {
                continue;
            };
            needed = needed.max(pade.needed());
            let numerator = from_u64(&field, &to_dimension(&pade.numerator, d0, prime));
            let denominator = from_u64(&field, &to_dimension(&pade.denominator, d0, prime));
            let Some((numerator, denominator)) = normalise(&field, &numerator, &denominator) else {
                return Err(SolverError::Certification(format!(
                    "a zero denominator of coefficient {index} at the prime {prime}"
                )));
            };
            check_image_at(
                &field,
                &numerator,
                &denominator,
                d1,
                check[index],
                index,
                prime,
            )?;
            match lifts[index].add(&field, &numerator, &denominator) {
                LiftStatus::Stable => {
                    done[index] = true;
                    record.accepted += 1;
                }
                _ => still_open += 1,
            }
        }
        record.needed = needed;
        known = (still_open > 0).then_some(needed);
        record.wall_seconds = prime_started.elapsed().as_secs_f64();
        report.primes.push(record);
    }
    let mut functions: Vec<RationalFunction> = lifts
        .iter()
        .map(|lift| lift.result().cloned())
        .collect::<Option<_>>()
        .ok_or_else(|| SolverError::Certification("internal: an open function".into()))?;
    if series.fault == Some(SeriesFault::ChangedFunction)
        && let Some(first) = functions.first_mut()
    {
        first.numerator[0] = &first.numerator[0] + &symbolica::domains::rational::Rational::one();
    }
    // A scalar value at a fresh prime, as the scalar reconstruction (FireFly Alg. 3).
    let mut verification = Vec::new();
    let mut chosen = None;
    for prime in primes.by_ref() {
        let field = Zp64::new(prime);
        if functions
            .iter()
            .any(|function| function.image(&field).is_none())
        {
            continue;
        }
        if let Some(at) = function.at_prime(prime) {
            chosen = Some((prime, at));
            break;
        }
    }
    let (prime, at) = chosen.ok_or_else(|| {
        SolverError::Certification("no fresh prime for the verification (series)".into())
    })?;
    let field = Zp64::new(prime);
    let images: Vec<_> = functions
        .iter()
        .map(|function| function.image(&field).expect("checked"))
        .collect();
    let mut random =
        rand::rngs::StdRng::seed_from_u64(plan.seed ^ prime.rotate_left(17) ^ 0x7665_7269_6679);
    let mut checked = 0usize;
    for _ in 0..64 {
        let x = random.random_range(1..prime);
        let point = field.to_element(x);
        let mut predicted = Vec::with_capacity(images.len());
        let mut pole = false;
        for (numerator, denominator) in &images {
            let d = horner(&field, denominator, &point);
            match field.try_inv(&d) {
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
        let Some(Ok(values)) = at.probe(&[x]).pop() else {
            continue;
        };
        report.verification_values += 1;
        if values.len() != functions.len()
            || values
                .iter()
                .zip(&predicted)
                .any(|(value, expected)| *value != field.from_element(expected))
        {
            return Err(SolverError::Certification(format!(
                "fresh-prime verification failed at the prime {prime} (series)"
            )));
        }
        checked += 1;
        break;
    }
    if checked == 0 {
        return Err(SolverError::Certification(format!(
            "no usable verification point at the prime {prime} (series)"
        )));
    }
    verification.push(prime);
    Ok((
        functions,
        Run {
            verification_primes: verification,
            series: report,
        },
        series_seconds,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIME: u64 = 2_305_843_009_213_693_951;

    fn evaluate(polynomial: &[u64], x: u64) -> u64 {
        polynomial
            .iter()
            .rev()
            .fold(0u64, |value, &c| (mul(value, x, PRIME) + c) % PRIME)
    }

    /// Series of random rational functions in `d` at `d0`: the approximant has their
    /// degrees with enough orders and is refused with one order too few.
    #[test]
    fn pade_recovers_rational_functions_and_refuses_short_series() {
        let mut random = rand::rngs::StdRng::seed_from_u64(11);
        for (n, m) in [(0, 0), (3, 0), (0, 4), (5, 7), (20, 13), (40, 40)] {
            let numerator: Vec<u64> = (0..=n).map(|_| random.random_range(1..PRIME)).collect();
            let denominator: Vec<u64> = (0..=m).map(|_| random.random_range(1..PRIME)).collect();
            let d0 = random.random_range(1..PRIME);
            for surplus in [1usize, 4] {
                let orders = n + m + 1 + surplus;
                let num = at_shift(&numerator, d0, orders, PRIME);
                let den = at_shift(&denominator, d0, orders, PRIME);
                // The series by long division.
                let lead = inverse(den[0], PRIME);
                let mut series = vec![0u64; orders];
                for k in 0..orders {
                    let mut value = num[k];
                    for j in 1..=k.min(den.len() - 1) {
                        value = sub(value, mul(den[j], series[k - j], PRIME), PRIME);
                    }
                    series[k] = mul(value, lead, PRIME);
                }
                let found = pade(&series, PRIME).expect("an approximant");
                assert_eq!(found.needed(), n + m + 1, "({n}, {m})");
                assert_eq!(found.surplus, surplus);
                // Back in d: the same function at a random point.
                let a = to_dimension(&found.numerator, d0, PRIME);
                let b = to_dimension(&found.denominator, d0, PRIME);
                let x = random.random_range(1..PRIME);
                let left = mul(evaluate(&a, x), evaluate(&denominator, x), PRIME);
                let right = mul(evaluate(&numerator, x), evaluate(&b, x), PRIME);
                assert_eq!(left, right, "({n}, {m})");
                if n + m > 0 {
                    // One order fewer than the degrees need: no approximant that
                    // leaves an order unused.
                    let short = &series[..n + m];
                    assert!(
                        pade(short, PRIME).is_none_or(|p| p.surplus == 0),
                        "({n}, {m})"
                    );
                }
            }
        }
        assert_eq!(pade(&[0, 0, 0], PRIME).unwrap().needed(), 1);
    }

    #[test]
    fn shifts_are_inverse() {
        let polynomial = vec![3u64, 0, 7, 1, 9];
        let d0 = 123_456_789;
        let there = at_shift(&polynomial, d0, 10, PRIME);
        assert_eq!(to_dimension(&there[..5], d0, PRIME), polynomial);
    }

    /// The `d1` check of an image: the scalar value passes; another value is refused,
    /// and so is an image with a zero denominator at `d1` (a pole where the scalar value
    /// is finite), which is never skipped into the lift.
    #[test]
    fn images_with_a_pole_at_the_check_point_are_refused() {
        let field = Zp64::new(PRIME);
        let d1 = 12_345u64;
        // f(d) = (d + 2) / (d - 5), finite at d1.
        let numerator = from_u64(&field, &[2, 1]);
        let denominator = from_u64(&field, &[PRIME - 5, 1]);
        let value = mul(d1 + 2, inverse(d1 - 5, PRIME), PRIME);
        check_image_at(&field, &numerator, &denominator, d1, value, 0, PRIME).unwrap();
        let wrong = check_image_at(
            &field,
            &numerator,
            &denominator,
            d1,
            (value + 1) % PRIME,
            0,
            PRIME,
        )
        .unwrap_err();
        assert!(matches!(wrong, SolverError::Certification(_)), "{wrong}");
        assert!(
            wrong.to_string().contains("does not give the scalar value"),
            "{wrong}"
        );
        // The image (d + 2) / (d - d1): its denominator vanishes at d1.
        let pole = from_u64(&field, &[PRIME - d1, 1]);
        let refused = check_image_at(&field, &numerator, &pole, d1, value, 3, PRIME).unwrap_err();
        assert!(
            matches!(refused, SolverError::Certification(_)),
            "{refused}"
        );
        let text = refused.to_string();
        assert!(
            text.contains("coefficient 3")
                && text.contains(&format!("d1 = {d1}"))
                && text.contains(&format!("prime {PRIME}"))
                && text.contains("pole"),
            "{text}"
        );
    }
}
