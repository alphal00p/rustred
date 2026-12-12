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
//! 3. every coefficient's Padé approximant ([`unique_pade`]: extended Euclid on `t^N`
//!    and the series, the step with the largest quotient) is its image modulo `p`; it
//!    is accepted when it leaves at least `surplus` orders unused. The first prime
//!    doubles `N` until every coefficient is accepted, every series sweep at the same
//!    `d0` extending the one before ([`ExactSeriesOptions::extend`],
//!    [`SeriesResume`]: only the new orders are swept). Later primes take what the
//!    open coefficients need plus the surplus (at most `max_orders`): with
//!    [`ExactSeriesOptions::known_denominators`] a coefficient whose first image has
//!    linear factors with small rational roots in its denominator
//!    ([`factors::small_roots`]) is fitted as its series times their product, whose
//!    approximant is the numerator over the rest of the denominator (`deg numerator +
//!    deg rest + 1` orders instead of `deg numerator + deg denominator + 1`). Such a
//!    fit that disagrees (no approximant with the surplus, other degrees than the
//!    first image, another value at `d1`) falls back to the full approximant, with
//!    more orders swept at the same `d0` when needed;
//! 4. the images, shifted back to `d`, must give the scalar value at `d1`. An image
//!    whose denominator vanishes at `d1` cannot be checked there: another scalar value
//!    at a fresh `d1` checks all images again (at most `attempts` points `d1`), and
//!    with none left the prime fails. No image enters the lift unchecked.
//!
//! The images are lifted to Q by the CRT and the Wang / MQRR race of the scalar
//! reconstruction ([`Lift`], accepted when stable over two primes), and the
//! functions are verified against a scalar value at a fresh prime, as the scalar
//! reconstruction does (FireFly Alg. 3).
//!
//! With a certificate, every scalar value (the checks and the verification) is a
//! certified sweep, and the series sweeps are certified through them: an image is
//! used only after it gave the certified value at `d1`, and the lifted functions
//! only after they gave the certified value at the fresh prime
//! ([`ExactReport::certified`]). Without a certificate nothing is certified.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use symbolica::domains::RingOps;
use symbolica::domains::finite_field::{FiniteFieldCore, ToFiniteField, Zp64};
use symbolica::prelude::Ring;

use crate::algebra::reconstruct::factors::{self, SmallRoot};
use crate::algebra::reconstruct::poly::{from_u64, horner, normalise, to_u64};
use crate::algebra::reconstruct::{
    Lift, LiftStatus, PrimeBlackBox, RationalFunction, Zp, series_quotient, taylor_shift,
    unique_pade,
};
use crate::algebra::{Coefficient, CoefficientPolynomial};

use super::super::super::SolverError;
use super::super::point::SweepPoint;
use super::super::structure::REFUSED;
use super::super::sweep::{Demand, SeriesOptions, SeriesResume, SweepFault};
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
    /// Block width of the pushes of the series sweeps (by default
    /// [`SeriesOptions::DEFAULT_PUSH_BLOCK_WIDTH`], as a series sweep).
    pub block: usize,
    /// Points `d0` tried per prime before the prime is given up; also the points
    /// `d1` of its check (another `d1` when an image has a pole at it).
    pub attempts: usize,
    /// Later primes fit a coefficient whose first image has linear factors with small
    /// rational roots in its denominator as its series times their product: fewer
    /// orders, the same images (a fit that disagrees is redone in full).
    pub known_denominators: bool,
    /// A series sweep of more orders at the same `d0` extends the one before instead
    /// of starting at order 0 (what its sectors carry is held until the point is
    /// done).
    pub extend: bool,
    /// Test hook: a fault that a check must see.
    #[doc(hidden)]
    pub fault: Option<SeriesFault>,
    /// Test hook: the first points `d0` of every prime.
    #[doc(hidden)]
    pub forced_points: Vec<u64>,
}

impl ExactSeriesOptions {
    /// The options a reduction refuses: no orders, block width or attempts, the most
    /// orders below the first, and no surplus (with no order to spare any split of
    /// the degrees fits a series, so no approximant would be the function).
    pub fn validate(&self) -> Result<(), SolverError> {
        if self.first_orders == 0
            || self.block == 0
            || self.attempts == 0
            || self.max_orders < self.first_orders
        {
            return Err(SolverError::InvalidInput(
                "series options: orders, block width and attempts must be positive, the most orders at least the first"
                    .into(),
            ));
        }
        if self.surplus == 0 {
            return Err(SolverError::InvalidInput(
                "series options: the surplus must be at least one (an approximant that leaves no order unused is not the function)"
                    .into(),
            ));
        }
        Ok(())
    }
}

impl Default for ExactSeriesOptions {
    fn default() -> Self {
        Self {
            first_orders: 64,
            surplus: 8,
            max_orders: 1 << 14,
            block: SeriesOptions::DEFAULT_PUSH_BLOCK_WIDTH,
            attempts: 8,
            known_denominators: true,
            extend: true,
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
    /// The first open image of every prime counts as having a pole at the first
    /// point `d1` of the prime's check.
    PoleAtCheck,
    /// The known denominator factors of every coefficient get the factor `d - 7919`,
    /// which no coefficient has: a fit with them needs one order more than the
    /// coefficient alone, and the fits short of it fall back to full approximants.
    WrongDenominator,
    /// The first image of every prime fitted with known denominator factors is wrong
    /// by one in the constant term of its numerator: the check at `d1` sees it, and
    /// the coefficient falls back to its full approximant.
    ChangedKnownImage,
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
    /// Scalar points `d1` of the check: more than one when an image had a pole at
    /// one.
    #[serde(default)]
    pub check_points: usize,
    /// Largest orders that the open coefficients fitted with known denominator
    /// factors need (numerator degree + degree of the rest of the denominator + 1).
    #[serde(default)]
    pub reduced: usize,
    /// Open coefficients whose image is a fit with known denominator factors, and
    /// those whose fit with them disagreed and that were fitted in full.
    #[serde(default)]
    pub known: usize,
    #[serde(default)]
    pub fallbacks: usize,
    /// Sweeps (of the demands or of relations) that extended a shorter one at the
    /// same point.
    #[serde(default)]
    pub extended: usize,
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
    /// Series sweeps and the orders swept by all of them (a sweep that extends one
    /// at the same point counts the orders it adds).
    pub sweeps: usize,
    pub orders: usize,
    pub surplus: usize,
    /// Scalar values: the checks of the primes and the verification.
    pub check_values: usize,
    pub verification_values: usize,
    /// Over the primes: images fitted with known denominator factors, fits with them
    /// redone in full, sweeps that extended a shorter one.
    #[serde(default)]
    pub known: usize,
    #[serde(default)]
    pub fallbacks: usize,
    #[serde(default)]
    pub extended: usize,
}

/// The image of a coefficient modulo a prime: numerator and denominator in `d`,
/// normalised.
type Image = (Vec<Zp>, Vec<Zp>);

/// What an image (in `d`, normalised) gives at a scalar point: `None` where its
/// denominator vanishes (it cannot be checked there), else whether it gives the
/// value.
fn image_at(
    field: &Zp64,
    numerator: &[Zp],
    denominator: &[Zp],
    d1: u64,
    value: u64,
) -> Option<bool> {
    let x = field.to_element(d1);
    let inverse = field.try_inv(&horner(field, denominator, &x))?;
    let predicted = field.mul(&horner(field, numerator, &x), &inverse);
    Some(field.from_element(&predicted) == value)
}

/// The check of one coefficient's image (in `d`, normalised) at the prime's scalar
/// point `d1`, whose scalar value `value` is finite. `normalise` has cancelled the
/// common factors, so a denominator that vanishes at `d1` is a pole that the
/// coefficient does not have at a check of its own: refused like a wrong value,
/// never skipped. [`run`] checks all images again at another `d1` then.
fn check_image_at(
    field: &Zp64,
    numerator: &[Zp],
    denominator: &[Zp],
    d1: u64,
    value: u64,
    index: usize,
    prime: u64,
) -> Result<(), SolverError> {
    match image_at(field, numerator, denominator, d1, value) {
        Some(true) => Ok(()),
        None => Err(SolverError::Certification(format!(
            "the series of coefficient {index} has a pole at the scalar point d1 = {d1} of the prime {prime}, where its scalar value is finite (d0-series check)"
        ))),
        Some(false) => Err(SolverError::Certification(format!(
            "the series of coefficient {index} does not give the scalar value at a second point of the prime {prime} (d0-series check)"
        ))),
    }
}

/// What the check of the images at one scalar point found.
#[derive(Debug, PartialEq, Eq)]
enum Checked {
    /// Every image gives the value.
    Pass,
    /// Images fitted with known denominator factors that give another value: they
    /// are fitted again in full.
    Disagree(Vec<usize>),
    /// The first image whose denominator vanishes at the point: all of them are
    /// checked at another point.
    Pole(usize),
}

/// The check of all images at one scalar point `d1` with the values `check`: an
/// error for an image fitted in full that gives another value; the images fitted
/// with known denominator factors (`known`) that give another value; else the first
/// image (if any) whose denominator vanishes at `d1`, which must be checked at
/// another point. `pole` (a test hook) makes the first image count as one with a
/// pole.
fn check_images(
    field: &Zp64,
    images: &[Option<Image>],
    known: &[bool],
    d1: u64,
    check: &[u64],
    prime: u64,
    pole: bool,
) -> Result<Checked, SolverError> {
    let mut first_pole = None;
    let mut disagree = Vec::new();
    for (index, image) in images.iter().enumerate() {
        let Some((numerator, denominator)) = image else {
            continue;
        };
        let at = if pole && first_pole.is_none() {
            None
        } else {
            image_at(field, numerator, denominator, d1, check[index])
        };
        match at {
            Some(true) => {}
            Some(false) if known[index] => disagree.push(index),
            Some(false) => {
                return Err(check_image_at(
                    field,
                    numerator,
                    denominator,
                    d1,
                    check[index],
                    index,
                    prime,
                )
                .expect_err("another value"));
            }
            None => {
                first_pole.get_or_insert(index);
            }
        }
    }
    Ok(if disagree.is_empty() {
        first_pole.map_or(Checked::Pass, Checked::Pole)
    } else {
        Checked::Disagree(disagree)
    })
}

/// The degree of a polynomial (zero for zero).
fn degree_of(field: &Zp64, polynomial: &[Zp]) -> usize {
    polynomial
        .iter()
        .rposition(|coefficient| !field.is_zero(coefficient))
        .unwrap_or(0)
}

/// What the first full image of a coefficient tells the later primes: its degrees
/// and the linear factors with small rational roots of its denominator.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Shape {
    numerator: usize,
    denominator: usize,
    roots: Vec<SmallRoot>,
}

impl Shape {
    /// Orders of a full approximant, without the surplus.
    fn full(&self) -> usize {
        self.numerator + self.denominator + 1
    }

    /// Orders of an approximant of the series times the known factors.
    fn reduced(&self) -> usize {
        self.numerator
            + self
                .denominator
                .saturating_sub(factors::degree(&self.roots))
            + 1
    }

    /// The orders that a fit needs, with the known factors or in full, plus the
    /// surplus.
    fn wanted(&self, known: bool, surplus: usize) -> usize {
        surplus + if known { self.reduced() } else { self.full() }
    }
}

/// The image of a coefficient (in `d`, normalised) from the Padé approximant of its
/// series at `d0`: `None` without one that leaves `surplus` orders unused.
fn full_image(
    field: &Zp64,
    series: &[Zp],
    d0: u64,
    surplus: usize,
    index: usize,
    prime: u64,
) -> Result<Option<Image>, SolverError> {
    let Some(pade) = unique_pade(field, series).filter(|pade| pade.surplus >= surplus) else {
        return Ok(None);
    };
    let numerator = to_dimension(field, &pade.numerator, d0);
    let denominator = to_dimension(field, &pade.denominator, d0);
    normalise(field, &numerator, &denominator)
        .map(Some)
        .ok_or_else(|| {
            SolverError::Certification(format!(
                "a zero denominator of coefficient {index} at the prime {prime}"
            ))
        })
}

/// The image of a coefficient (in `d`, normalised) from its series at `d0` and
/// linear factors `roots` of its denominator: the approximant of the series times
/// their product (in `t`) is the numerator over the rest of the denominator (a factor
/// that the coefficient lacks cancels, at the cost of its orders). `None` without one
/// that leaves `surplus` orders unused, or with other degrees than `shape`'s (an
/// unlucky prime, this one or the first image's).
fn known_image(
    field: &Zp64,
    series: &[Zp],
    d0: u64,
    shape: &Shape,
    roots: &[SmallRoot],
    surplus: usize,
) -> Option<Image> {
    let x0 = field.to_element(d0 % field.get_prime());
    let product = taylor_shift(
        field,
        &factors::times_factors(field, &[field.one()], roots),
        &x0,
    );
    let mut times = vec![field.zero(); series.len()];
    for (i, a) in series.iter().enumerate() {
        if field.is_zero(a) {
            continue;
        }
        for (j, b) in product.iter().enumerate().take(series.len() - i) {
            field.add_assign(&mut times[i + j], &field.mul(a, b));
        }
    }
    let pade = unique_pade(field, &times).filter(|pade| pade.surplus >= surplus)?;
    let numerator = to_dimension(field, &pade.numerator, d0);
    let denominator =
        factors::times_factors(field, &to_dimension(field, &pade.denominator, d0), roots);
    let (numerator, denominator) = normalise(field, &numerator, &denominator)?;
    (degree_of(field, &numerator) == shape.numerator
        && degree_of(field, &denominator) == shape.denominator)
        .then_some((numerator, denominator))
}

/// A polynomial in `t = d - d0` as a polynomial in `d`: `p(d - d0)`.
fn to_dimension(field: &Zp64, polynomial: &[Zp], d0: u64) -> Vec<Zp> {
    let minus_d0 = field.neg(&field.to_element(d0 % field.get_prime()));
    taylor_shift(field, polynomial, &minus_d0)
}

/// A coefficient polynomial of the family modulo the prime, dense in its only
/// variable (the dimension).
fn univariate(polynomial: &CoefficientPolynomial, field: &Zp64) -> Result<Vec<Zp>, SolverError> {
    let mut out = vec![field.zero()];
    for term in polynomial {
        if term.exponents.iter().skip(1).any(|&exponent| exponent != 0) {
            return Err(SolverError::InvalidInput(
                "a series needs coefficients of the dimension alone".into(),
            ));
        }
        let degree = term.exponents.first().copied().unwrap_or(0) as usize;
        if out.len() <= degree {
            out.resize(degree + 1, field.zero());
        }
        field.add_assign(&mut out[degree], &term.coefficient.to_finite_field(field));
    }
    Ok(out)
}

/// The Taylor series of a coefficient at `d0` modulo `t^orders`; `None` at a pole.
fn coefficient_series(
    coefficient: &Coefficient,
    field: &Zp64,
    d0: u64,
    orders: usize,
) -> Result<Option<Vec<Zp>>, SolverError> {
    let x0 = field.to_element(d0 % field.get_prime());
    let numerator = taylor_shift(field, &univariate(&coefficient.numerator, field)?, &x0);
    let denominator = taylor_shift(field, &univariate(&coefficient.denominator, field)?, &x0);
    Ok(series_quotient(field, &numerator, &denominator, orders))
}

/// The sums at a point as series of `orders` orders (right-hand side `m * orders + k`
/// is order `k` of sum `m`); `None` at a pole of a coefficient.
pub(super) fn demands_series_at(
    sums: &[BTreeMap<Vec<i16>, Coefficient>],
    point: &SweepPoint,
    orders: usize,
) -> Result<Option<Vec<Demand>>, SolverError> {
    let field = Zp64::new(point.prime());
    let d0 = point.arith().to_u64(point.dimension());
    let mut demands = vec![Demand::new(); sums.len() * orders];
    for (index, sum) in sums.iter().enumerate() {
        for (powers, coefficient) in sum {
            let Some(series) = coefficient_series(coefficient, &field, d0, orders)? else {
                return Ok(None);
            };
            for (order, value) in series.iter().enumerate() {
                if !field.is_zero(value) {
                    demands[index * orders + order]
                        .push((powers.clone(), field.from_element(value)));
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
    series.validate()?;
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
    let scalar_certified = tally.certified.load(Ordering::Relaxed) as usize;
    let Run {
        verification_primes: verification,
        series: series_report,
    } = run;
    let primes: Vec<u64> = series_report
        .primes
        .iter()
        .map(|prime| prime.prime)
        .collect();
    let series_certified =
        certified_series_sweeps(options, scalar, scalar_certified, series_report.sweeps);
    Ok(ExactReduction {
        digest: plan.request.clone(),
        terminals: plan.keys.clone(),
        coefficients,
        report: ExactReport {
            // The series sweeps are values; certified through the scalar values
            // ([`certified_series_sweeps`]).
            values: scalar + series_report.sweeps,
            computed: scalar + series_report.sweeps,
            primes,
            verification_primes: verification,
            max_numerator_degree: numerator,
            max_denominator_degree: denominator,
            relations: plan.relations,
            raw_terminals: plan.raw_terminals,
            certified: scalar_certified + series_certified,
            larger_boxes: tally.larger.load(Ordering::Relaxed),
            core_seconds: tally.seconds() + series_seconds,
            wall_seconds: started.elapsed().as_secs_f64(),
            series: Some(series_report),
        },
    })
}

/// The series sweeps that count as certified: all of them when the reduction has a
/// certificate and every scalar value (`scalar_certified` of `scalar`: the checks at
/// `d1` and the verification) is a certified sweep, else none. With them certified,
/// no image of the result was used before it gave a certified scalar value at `d1`
/// of its prime, and the lifted functions gave a certified value at a fresh prime; a
/// series sweep with too few orders gave no image. Without a certificate (or with a
/// scalar value without the mark) the series sweeps are uncertified values.
fn certified_series_sweeps(
    options: &ExactOptions,
    scalar: usize,
    scalar_certified: usize,
    sweeps: usize,
) -> usize {
    if options.certificate.is_some() && scalar > 0 && scalar_certified == scalar {
        sweeps
    } else {
        0
    }
}

/// What [`run`] gives before the report is made.
struct Run {
    verification_primes: Vec<u64>,
    series: SeriesExactReport,
}

fn refused(error: &SolverError) -> bool {
    matches!(error, SolverError::Certification(message) if message.starts_with(REFUSED))
}

/// A scalar value at a point `d1` of a prime: `(d1, values, relations, seconds)`.
type ScalarValue = (u64, Vec<u64>, usize, f64);

/// A scalar value at a random point of the prime not in `avoid` ([`ScalarValue`]);
/// `None` when `attempts` points were refused.
fn check_value(
    at: &SweepFunctionAtPrime,
    random: &mut impl Rng,
    attempts: usize,
    avoid: &[u64],
    tally: &Tally,
    certified: bool,
    refused_points: &mut usize,
) -> Result<Option<ScalarValue>, SolverError> {
    let prime = at.prime();
    for _ in 0..attempts {
        let x = random.random_range(1 << 20..prime);
        if avoid.contains(&x) {
            *refused_points += 1;
            continue;
        }
        match at.values(&[x])?.pop().flatten() {
            None => *refused_points += 1,
            Some(Err(error)) if refused(&error) => *refused_points += 1,
            Some(Err(error)) => return Err(error),
            Some(Ok(value)) => {
                let seconds = value.sweep.processor_seconds + value.relations.processor_seconds;
                tally.add((prime, x), seconds, certified && value.sweep.telescoped);
                return Ok(Some((
                    x,
                    value.expressed.coefficients.concat(),
                    value.expressed.relations,
                    seconds,
                )));
            }
        }
    }
    Ok(None)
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
    // Per output: the degrees and denominator roots of its last full image.
    let mut shapes: Vec<Option<Shape>> = vec![None; outputs];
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
        let certified = options.certificate.is_some();
        let (d1, check, expected, check_seconds) = check_value(
            &at,
            &mut random,
            series.attempts,
            &[],
            tally,
            certified,
            &mut record.refused,
        )?
        .ok_or_else(|| {
            SolverError::Certification(format!(
                "no scalar value at {} points of the prime {prime}",
                series.attempts
            ))
        })?;
        record.check_seconds = check_seconds;
        record.check_points = 1;
        report.check_values += 1;
        // The open coefficients, and how each is fitted at this prime: with the known
        // factors of its denominator (with a shape that has some) or in full.
        let open_list: Vec<usize> = (0..outputs).filter(|&index| !done[index]).collect();
        let mut known_fit: Vec<bool> = (0..outputs)
            .map(|index| {
                !done[index]
                    && series.known_denominators
                    && shapes[index]
                        .as_ref()
                        .is_some_and(|shape| !shape.roots.is_empty())
            })
            .collect();
        // The first orders: what the open coefficients need (the first prime's
        // orders for one without a shape).
        let mut orders = open_list
            .iter()
            .map(|&index| {
                shapes[index].as_ref().map_or(series.first_orders, |shape| {
                    shape.wanted(known_fit[index], series.surplus)
                })
            })
            .max()
            .unwrap_or(series.first_orders)
            .min(series.max_orders);
        record.reduced = open_list
            .iter()
            .filter(|&&index| known_fit[index])
            .filter_map(|&index| shapes[index].as_ref().map(Shape::reduced))
            .max()
            .unwrap_or(0);
        let mut forced = series.forced_points.iter().copied();
        let mut attempts = 0usize;
        let (mut d1, mut check) = (d1, check);
        let mut avoid = vec![d1];
        // Points d1 drawn after the first that gave no value of the prime's kind.
        let mut check_refused = 0usize;
        let mut images: Vec<Option<Image>> = vec![None; outputs];
        let mut changed_known = false;
        let mut resume: Option<Arc<SeriesResume>> = None;
        let mut extended = 0usize;
        'points: loop {
            if attempts >= series.attempts {
                return Err(SolverError::Certification(format!(
                    "no series at {attempts} points of the prime {prime}"
                )));
            }
            let d0 = forced
                .next()
                .unwrap_or_else(|| random.random_range(1 << 20..prime));
            if avoid.contains(&(d0 % prime)) {
                attempts += 1;
                record.refused += 1;
                continue;
            }
            avoid.push(d0 % prime);
            // Every series sweep at this point extends the one before.
            extended += resume.take().map_or(0, |resume| resume.extended());
            resume = series.extend.then(|| Arc::new(SeriesResume::new()));
            images.iter_mut().for_each(|image| *image = None);
            // The coefficient series of the last sweep at this point, and its orders.
            let mut have: Option<Vec<Vec<u64>>> = None;
            let mut swept = 0usize;
            loop {
                if let Some(flat) = &have {
                    for &index in &open_list {
                        if images[index].is_some() {
                            continue;
                        }
                        let coefficient = from_u64(&field, &flat[index]);
                        if known_fit[index] {
                            let shape = shapes[index].as_ref().expect("a known fit has a shape");
                            let mut roots = shape.roots.clone();
                            if series.fault == Some(SeriesFault::WrongDenominator) {
                                roots.push(SmallRoot {
                                    numerator: 7919,
                                    denominator: 1,
                                    multiplicity: 1,
                                });
                            }
                            if let Some(mut image) =
                                known_image(&field, &coefficient, d0, shape, &roots, series.surplus)
                            {
                                if series.fault == Some(SeriesFault::ChangedKnownImage)
                                    && !changed_known
                                {
                                    changed_known = true;
                                    field.add_assign(&mut image.0[0], &field.one());
                                }
                                images[index] = Some(image);
                                continue;
                            }
                            known_fit[index] = false;
                            record.fallbacks += 1;
                        }
                        images[index] =
                            full_image(&field, &coefficient, d0, series.surplus, index, prime)?;
                    }
                    let missing = open_list
                        .iter()
                        .filter(|&&index| images[index].is_none())
                        .count();
                    if missing == 0 {
                        // The check at d1: a fit with known factors that gives another
                        // value is fitted in full; with an image that has a pole at d1,
                        // all of them are checked at a fresh d1.
                        let pole = series.fault == Some(SeriesFault::PoleAtCheck)
                            && record.check_points == 1;
                        match check_images(&field, &images, &known_fit, d1, &check, prime, pole)? {
                            Checked::Pass => break 'points,
                            Checked::Disagree(list) => {
                                for index in list {
                                    images[index] = None;
                                    known_fit[index] = false;
                                    record.fallbacks += 1;
                                    if record.reasons.len() < 8 {
                                        record.reasons.push(format!(
                                            "d1 = {d1}: the fit of coefficient {index} with known denominator factors gives another value; fitted in full"
                                        ));
                                    }
                                }
                                continue;
                            }
                            Checked::Pole(index) => {
                                if record.reasons.len() < 8 {
                                    record.reasons.push(format!(
                                        "d1 = {d1}: the image of coefficient {index} has a pole"
                                    ));
                                }
                                let mut fresh = None;
                                while fresh.is_none() {
                                    if record.check_points + check_refused >= series.attempts {
                                        return Err(SolverError::Certification(format!(
                                            "the series of coefficient {index} has a pole at the scalar point d1 = {d1} of the prime {prime}, and no other of {} points d1 checks the images (d0-series check)",
                                            series.attempts
                                        )));
                                    }
                                    fresh = check_value(
                                        &at,
                                        &mut random,
                                        1,
                                        &avoid,
                                        tally,
                                        certified,
                                        &mut record.refused,
                                    )?
                                    .filter(|(_, _, relations, _)| *relations == expected);
                                    if fresh.is_none() {
                                        check_refused += 1;
                                    }
                                }
                                let (x, values, _, seconds) = fresh.expect("a value");
                                record.check_seconds += seconds;
                                record.check_points += 1;
                                report.check_values += 1;
                                avoid.push(x);
                                (d1, check) = (x, values);
                                continue;
                            }
                        }
                    }
                    // More orders for the coefficients without an image: what a shape
                    // says they need, else twice as many.
                    if orders >= series.max_orders {
                        return Err(SolverError::Certification(format!(
                            "{missing} coefficients have no Padé approximant with {} unused orders at {orders} orders (prime {prime})",
                            series.surplus
                        )));
                    }
                    orders = open_list
                        .iter()
                        .filter(|&&index| images[index].is_none())
                        .map(|&index| {
                            shapes[index]
                                .as_ref()
                                .map(|shape| shape.wanted(known_fit[index], series.surplus))
                                .filter(|&wanted| wanted > orders)
                                .unwrap_or(2 * orders)
                        })
                        .max()
                        .unwrap_or(2 * orders)
                        .min(series.max_orders);
                }
                let mut refuse = |record: &mut SeriesPrimeReport, reason: String| {
                    attempts += 1;
                    record.refused += 1;
                    if record.reasons.len() < 8 {
                        record.reasons.push(reason);
                    }
                };
                let value = match at.series_extending(
                    d0,
                    orders,
                    series.block,
                    Some(expected),
                    fault,
                    resume.as_ref(),
                ) {
                    Ok(Some(value)) => value,
                    Ok(None) => {
                        refuse(&mut record, format!("d0 = {d0}: a pole of the demands"));
                        continue 'points;
                    }
                    Err(error) if refused(&error) => {
                        refuse(&mut record, format!("d0 = {d0}: {error}"));
                        continue 'points;
                    }
                    Err(error) => return Err(error),
                };
                record.sweeps += 1;
                report.sweeps += 1;
                report.orders += if resume.is_some() {
                    orders - swept
                } else {
                    orders
                };
                swept = orders;
                record.orders = orders;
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
                have = Some(flat);
            }
        }
        // What the sectors carried for the extensions is not needed any more.
        record.extended = extended + resume.take().map_or(0, |resume| resume.extended());
        // The shapes of the full images (degrees, small roots of the denominator) for
        // the later primes, and the images lifted.
        let mut roots_of: std::collections::HashMap<Vec<u64>, Vec<SmallRoot>> =
            std::collections::HashMap::new();
        let mut needed = 0usize;
        for &index in &open_list {
            let (numerator, denominator) = images[index].take().expect("a checked image");
            let shape = Shape {
                numerator: degree_of(&field, &numerator),
                denominator: degree_of(&field, &denominator),
                roots: Vec::new(),
            };
            needed = needed.max(shape.full());
            if known_fit[index] {
                record.known += 1;
            } else {
                let roots = if series.known_denominators {
                    roots_of
                        .entry(to_u64(&field, &denominator))
                        .or_insert_with(|| factors::small_roots(&field, &denominator))
                        .clone()
                } else {
                    Vec::new()
                };
                shapes[index] = Some(Shape { roots, ..shape });
            }
            if lifts[index].add(&field, &numerator, &denominator) == LiftStatus::Stable {
                done[index] = true;
                record.accepted += 1;
            }
        }
        record.needed = needed;
        record.wall_seconds = prime_started.elapsed().as_secs_f64();
        report.known += record.known;
        report.fallbacks += record.fallbacks;
        report.extended += record.extended;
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
    use symbolica::domains::Field;

    use super::*;

    const PRIME: u64 = 2_305_843_009_213_693_951;

    fn value(field: &Zp64, numerator: &[Zp], denominator: &[Zp], x: u64) -> Zp {
        let x = field.to_element(x);
        field.div(
            &horner(field, numerator, &x),
            &horner(field, denominator, &x),
        )
    }

    /// Series of random rational functions in `d` at `d0` (as [`coefficient_series`]
    /// makes them): the approximant has their degrees with enough orders, gives the
    /// function back in `d`, and leaves no order unused with one order too few.
    #[test]
    fn pade_recovers_rational_functions_and_refuses_short_series() {
        let field = Zp64::new(PRIME);
        let mut random = rand::rngs::StdRng::seed_from_u64(11);
        let mut draw = |n: usize| -> Vec<Zp> {
            (0..=n)
                .map(|_| field.to_element(random.random_range(1..PRIME)))
                .collect()
        };
        for (n, m) in [(0, 0), (3, 0), (0, 4), (5, 7), (20, 13), (40, 40)] {
            let numerator = draw(n);
            let denominator = draw(m);
            let d0 = field.from_element(&draw(0)[0]);
            let x0 = field.to_element(d0);
            for surplus in [1usize, 4] {
                let orders = n + m + 1 + surplus;
                let series = series_quotient(
                    &field,
                    &taylor_shift(&field, &numerator, &x0),
                    &taylor_shift(&field, &denominator, &x0),
                    orders,
                )
                .unwrap();
                let found = unique_pade(&field, &series).expect("an approximant");
                assert_eq!(found.orders_used(), n + m + 1, "({n}, {m})");
                assert_eq!(found.surplus, surplus);
                // Back in d: the same function at a random point.
                let a = to_dimension(&field, &found.numerator, d0);
                let b = to_dimension(&field, &found.denominator, d0);
                let x = 987_654_321;
                assert_eq!(
                    value(&field, &a, &b, x),
                    value(&field, &numerator, &denominator, x),
                    "({n}, {m})"
                );
                if n + m > 0 {
                    // One order fewer than the degrees need: no approximant that
                    // leaves an order unused.
                    let short = &series[..n + m];
                    assert!(
                        unique_pade(&field, short).is_none_or(|pade| pade.surplus == 0),
                        "({n}, {m})"
                    );
                }
            }
        }
        let zero = unique_pade(&field, &from_u64(&field, &[0, 0, 0])).unwrap();
        assert_eq!((zero.orders_used(), zero.surplus), (1, 2));
    }

    /// The approximant after the largest quotient: `t / (1 + t)` from its series
    /// (the step after `t^8 = (1 + t) s - t` has the quotient `s div t`, of degree 6);
    /// `t^5 / 1` from `t^5` (quotient `t^3`); none from `1 + t^4` modulo `t^8`, whose
    /// two quotients `t^4 - 1` and `1 + t^4` tie; none from an empty series.
    #[test]
    fn unique_pade_takes_the_largest_quotient_and_refuses_ties() {
        let field = Zp64::new(PRIME);
        let e = |values: &[u64]| from_u64(&field, values);
        let minus = PRIME - 1;
        let found = unique_pade(&field, &e(&[0, 1, minus, 1, minus, 1, minus, 1])).unwrap();
        assert_eq!(found.numerator, e(&[0, 1]));
        assert_eq!(found.denominator, e(&[1, 1]));
        assert_eq!(found.surplus, 5);
        let found = unique_pade(&field, &e(&[0, 0, 0, 0, 0, 1, 0, 0])).unwrap();
        assert_eq!((found.degrees(), found.surplus), ((5, 0), 2));
        assert!(unique_pade(&field, &e(&[1, 0, 0, 0, 1, 0, 0, 0])).is_none());
        // t modulo t^2: quotient t, no order unused.
        let found = unique_pade(&field, &e(&[0, 1])).unwrap();
        assert_eq!((found.degrees(), found.surplus), ((1, 0), 0));
        assert!(unique_pade(&field, &[]).is_none());
    }

    #[test]
    fn shifts_are_inverse() {
        let field = Zp64::new(PRIME);
        let polynomial = from_u64(&field, &[3, 0, 7, 1, 9]);
        let d0 = 123_456_789;
        let mut there = taylor_shift(&field, &polynomial, &field.to_element(d0));
        there.resize(10, field.zero());
        assert_eq!(to_dimension(&field, &there[..5], d0), polynomial);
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
        let value = field.from_element(&self::value(&field, &numerator, &denominator, d1));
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
        // All images at once: the pole is reported (to be checked at another d1),
        // never passed; another value is an error, whichever image comes first.
        let good = Some((numerator.clone(), denominator.clone()));
        let images = vec![good.clone(), None, Some((numerator.clone(), pole.clone()))];
        let check = vec![value, 0, value];
        let full = [false; 3];
        assert_eq!(
            check_images(&field, &images, &full, d1, &check, PRIME, false).unwrap(),
            Checked::Pole(2)
        );
        assert_eq!(
            check_images(&field, &images[..2], &full, d1, &check, PRIME, false).unwrap(),
            Checked::Pass
        );
        assert_eq!(
            check_images(&field, &images[..2], &full, d1, &check, PRIME, true).unwrap(),
            Checked::Pole(0)
        );
        let mut differs = check.clone();
        differs[0] = (value + 1) % PRIME;
        assert!(check_images(&field, &images, &full, d1, &differs, PRIME, false).is_err());
        // A fit with known denominator factors that gives another value is fitted in
        // full again (before any pole is looked at).
        assert_eq!(
            check_images(
                &field,
                &images,
                &[true, false, false],
                d1,
                &differs,
                PRIME,
                false
            )
            .unwrap(),
            Checked::Disagree(vec![0])
        );
        // At another point the image with the pole at d1 is checked like any other.
        let other = 777u64;
        let at_other: Vec<u64> = [&good, &None, &Some((numerator.clone(), pole.clone()))]
            .iter()
            .map(|image| {
                image.as_ref().map_or(0, |(n, m)| {
                    field.from_element(&self::value(&field, n, m, other))
                })
            })
            .collect();
        assert_eq!(
            check_images(&field, &images, &full, other, &at_other, PRIME, false).unwrap(),
            Checked::Pass
        );
    }

    /// A coefficient fitted with the linear factors of its denominator needs only the
    /// numerator's and the rest's orders, and gives the full image; a factor that it
    /// lacks or a root that is not one needs more orders (at the orders of the fit no
    /// approximant has the surplus: the fit disagrees and falls back), and with them
    /// cancels.
    #[test]
    fn known_denominator_factors_fit_with_fewer_orders() {
        let field = Zp64::new(PRIME);
        let element = |v: i64| {
            let e = field.to_element(v.unsigned_abs());
            if v < 0 { field.neg(&e) } else { e }
        };
        // f(d) = (3 d^3 - d + 7) / ((2 d - 7)^2 (d + 4) (d^2 + 5)): numerator degree 3,
        // denominator degree 5 with linear factors of degree 3.
        let numerator: Vec<Zp> = [7, -1, 0, 3].iter().map(|&v| element(v)).collect();
        let rest: Vec<Zp> = [5, 0, 1].iter().map(|&v| element(v)).collect();
        let roots = vec![
            SmallRoot {
                numerator: 7,
                denominator: 2,
                multiplicity: 2,
            },
            SmallRoot {
                numerator: -4,
                denominator: 1,
                multiplicity: 1,
            },
        ];
        let denominator = factors::times_factors(&field, &rest, &roots);
        let (want_numerator, want_denominator) =
            normalise(&field, &numerator, &denominator).unwrap();
        let found = factors::small_roots(&field, &want_denominator);
        assert_eq!(factors::degree(&found), 3);
        let shape = Shape {
            numerator: 3,
            denominator: 5,
            roots: found.clone(),
        };
        assert_eq!((shape.full(), shape.reduced()), (9, 6));
        let d0 = 987_654_321u64;
        let x0 = field.to_element(d0);
        let series_of = |orders: usize| {
            series_quotient(
                &field,
                &taylor_shift(&field, &numerator, &x0),
                &taylor_shift(&field, &denominator, &x0),
                orders,
            )
            .unwrap()
        };
        let surplus = 2;
        // With the factors: reduced + surplus orders are enough, one fewer is not.
        let short = series_of(shape.wanted(true, surplus));
        assert_eq!(
            known_image(&field, &short, d0, &shape, &found, surplus),
            Some((want_numerator.clone(), want_denominator.clone()))
        );
        assert_eq!(
            known_image(
                &field,
                &short[..short.len() - 1],
                d0,
                &shape,
                &found,
                surplus
            ),
            None
        );
        // In full the same orders are too few.
        assert_eq!(
            full_image(&field, &short, d0, surplus, 0, PRIME).unwrap(),
            None
        );
        let long = series_of(shape.wanted(false, surplus));
        assert_eq!(
            full_image(&field, &long, d0, surplus, 0, PRIME).unwrap(),
            Some((want_numerator.clone(), want_denominator.clone()))
        );
        // A factor that the coefficient lacks: one order more is needed (and with it
        // the factor cancels); a root that is not one (here 9 for -4): two more.
        let mut extra = found.clone();
        extra.push(SmallRoot {
            numerator: 7919,
            denominator: 1,
            multiplicity: 1,
        });
        assert_eq!(
            known_image(&field, &short, d0, &shape, &extra, surplus),
            None
        );
        let more = series_of(shape.wanted(true, surplus) + 1);
        assert_eq!(
            known_image(&field, &more, d0, &shape, &extra, surplus),
            Some((want_numerator.clone(), want_denominator.clone()))
        );
        let mut false_root = found.clone();
        assert_eq!(
            (false_root[0].numerator, false_root[0].denominator),
            (-4, 1)
        );
        false_root[0].numerator = 9;
        assert_eq!(
            known_image(&field, &short, d0, &shape, &false_root, surplus),
            None
        );
        assert_eq!(
            known_image(&field, &long, d0, &shape, &false_root, surplus),
            Some((want_numerator.clone(), want_denominator.clone()))
        );
    }
}
