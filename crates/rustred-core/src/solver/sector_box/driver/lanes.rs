//! Materialisation entry points of a session that has a modular selection:
//! the request (exact selected system, routed targets, parameter split),
//! the explicit-sample probe, the finite-field and exact lanes, and the
//! certificates.

use std::sync::Arc;

use rand::{Rng, SeedableRng};
use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
use symbolica::prelude::{Integer, Rational};

use crate::algebra::reconstruct::rational_image;
use crate::algebra::{Coefficient, CoefficientPolynomial};

use super::super::super::discovery::ColumnComparator;
use super::super::super::{Integral, SolverError};
use super::super::BoxPhase;
use super::super::exact::{self, BoxCertificate};
use super::super::ff::{self, FfOptions};
use super::super::harness::HarnessFamily;
use super::super::output::{BoxProvenance, BoxRules, BoxSolution, ExactSolution, coefficient_of};
use super::super::probe::{self, LaneRequest};
use super::super::router::integral_bits;
use super::super::rows::ZpRowFactory;
use super::super::system::ExactRowBuilder;
use super::BoxLaportaSession;

/// The default prime of probabilistic certificates: the largest prime
/// below `2^63`. Every reconstruction prime of the finite-field lane lies
/// below `2^62`, so this prime is independent of every reconstruction.
pub const DEFAULT_CERTIFICATE_PRIME: u64 = 9_223_372_036_854_775_783;

/// Points a probabilistic certificate tries before it reports a special
/// point ([`crate::solver::SolverError::UnluckyBoxSample`]) instead of a verdict.
pub const CERTIFICATE_POINTS: usize = 8;

/// Parameter values fixed before materialisation, as constant exact
/// coefficients (the bridge's representation).
#[derive(Clone, Debug, Default)]
pub struct ParameterAssignment {
    pub values: Vec<(String, Coefficient)>,
}

/// Materialisation lane of [`BoxLaportaSession::materialize`].
#[derive(Clone, Debug)]
pub enum Lane {
    /// Replay of the selected rows over Q(free parameters): any number of
    /// free parameters.
    Exact,
    /// Univariate reconstruction in the one parameter left free.
    FiniteField(FfOptions),
}

/// A parameter value given as a constant exact coefficient.
fn constant_rational(name: &str, coefficient: &Coefficient) -> Result<Rational, SolverError> {
    let constant = |polynomial: &CoefficientPolynomial| {
        if !polynomial.is_constant() {
            return None;
        }
        Some(
            polynomial
                .into_iter()
                .next()
                .map_or_else(Integer::zero, |term| term.coefficient.clone()),
        )
    };
    match (
        constant(&coefficient.numerator),
        constant(&coefficient.denominator),
    ) {
        (Some(numerator), Some(denominator)) if !denominator.is_zero() => {
            Ok(Rational::from((numerator, denominator)))
        }
        _ => Err(SolverError::InvalidInput(format!(
            "fixed value of {name} is not a rational constant"
        ))),
    }
}

fn is_odd_prime_below_2_63(prime: u64) -> bool {
    (3..1 << 63).contains(&prime) && Integer::from(prime).is_prime(0)
}

/// An explicit point (every family parameter fixed) and a prime, for
/// reproducible comparisons with an oracle evaluated at the same point
/// modulo the same prime (Kira `numerical_points` with `--prime_user`,
/// arXiv:2505.20197 §3.4).
#[derive(Clone, Debug, PartialEq)]
pub struct ExplicitSample {
    /// An odd prime below `2^63`.
    pub prime: u64,
    /// `(parameter name, value)` for every family parameter.
    pub point: Vec<(String, Rational)>,
}

/// `(target, master)` values of one [`ExplicitSample`].
#[derive(Clone, Debug, PartialEq)]
pub struct ExplicitTable<const N: usize> {
    pub sample: ExplicitSample,
    pub targets: Vec<[i16; N]>,
    /// Masters in column order (hardest first).
    pub masters: Vec<[i16; N]>,
    /// `values[t][m]`: coefficient of `masters[m]` in `targets[t]`,
    /// canonical residues modulo `sample.prime`.
    pub values: Vec<Vec<u64>>,
}

fn powers<const N: usize>(integral: &Integral<N>) -> [i16; N] {
    std::array::from_fn(|axis| integral[axis].value())
}

impl<const N: usize> BoxLaportaSession<N> {
    /// The `(target, master)` values at one explicit point modulo one prime.
    ///
    /// The selected rows are compiled at the point and eliminated along the
    /// modular pivots (the bunch kernel of the finite-field lane), and the
    /// result is cross-checked with an independent reference elimination
    /// (Symbolica's sparse row reducer with pivot search). Every target must
    /// have been demanded by [`Self::extend`].
    ///
    /// Errors: [`SolverError::InvalidInput`] for a target that was not
    /// demanded, a parameter that is unknown, fixed twice or not fixed, or a
    /// prime that is not an odd prime below `2^63`;
    /// [`SolverError::UnluckyBoxSample`] when the point is special modulo the
    /// prime (a pole of a fixed value or of a row coefficient, a vanishing
    /// modular pivot, a different pivot structure, or a nonzero coefficient
    /// outside the masters); [`SolverError::Certification`] when the two
    /// eliminations disagree.
    pub fn probe_explicit(
        &mut self,
        targets: &[[i16; N]],
        sample: &ExplicitSample,
    ) -> Result<ExplicitTable<N>, SolverError> {
        let clock = std::time::Instant::now();
        let (request, masters) = self.lane_request(targets, &sample.point)?;
        if std::env::var_os("RUSTRED_SB_PROGRESS").is_some() {
            eprintln!(
                "[sector-box] explicit sample: lane request (selected rows over Q from provenance) {:.2}s",
                clock.elapsed().as_secs_f64()
            );
        }
        let values = probe::probe_explicit(&request, sample.prime)?;
        Ok(ExplicitTable {
            sample: sample.clone(),
            targets: targets.to_vec(),
            values: split_rows(values, targets.len(), masters.len()),
            masters,
        })
    }

    /// solve-t266: the `(target, master)` values at one explicit point modulo
    /// one prime, with the selected rows built modulo the prime AT the point
    /// by the Zp row factory ([`ZpRowFactory::at_parameters`], the template
    /// compiler of the modular pass) instead of exact rows over Q(params)
    /// compiled at the point: no exact system, no compiled coefficients. The
    /// rows are eliminated by the bunch kernel along the modular pivots
    /// ([`probe::zp_kernel`]); with `reference` the same rows are eliminated
    /// again by the independent reference elimination (Symbolica's sparse row
    /// reducer with pivot search) and a disagreement is refused. The exact
    /// path ([`Self::probe_explicit`]) stays available: it also checks the
    /// row instantiation (exact rows) against the modular one.
    ///
    /// Errors: as [`Self::probe_explicit`].
    pub fn probe_explicit_zp(
        &mut self,
        targets: &[[i16; N]],
        sample: &ExplicitSample,
        reference: bool,
    ) -> Result<ExplicitTable<N>, SolverError> {
        use rayon::prelude::*;
        let started = std::time::Instant::now();
        let progress = std::env::var_os("RUSTRED_SB_PROGRESS").is_some();
        let prime = sample.prime;
        if !is_odd_prime_below_2_63(prime) {
            return Err(SolverError::InvalidInput(format!(
                "explicit sample prime {prime} is not an odd prime below 2^63"
            )));
        }
        let selection = self.selection.as_ref().ok_or_else(|| {
            SolverError::InvalidInput(
                "materialisation needs a modular selection; extend first".into(),
            )
        })?;
        for values in targets {
            self.check_powers(values)?;
            for key in self.factory.route_keys(values)? {
                if !self.demand.contains(&key) {
                    return Err(SolverError::InvalidInput(format!(
                        "target {values:?} was not demanded (route key {key:?}); extend first"
                    )));
                }
            }
        }
        let context = self.family.coefficient_context().clone();
        let names = context.parameter_names();
        let mut fixed: Vec<Option<Rational>> = vec![None; names.len()];
        for (name, value) in &sample.point {
            let index = names
                .iter()
                .position(|candidate| candidate == name)
                .ok_or_else(|| {
                    SolverError::InvalidInput(format!("unknown family parameter {name}"))
                })?;
            if fixed[index].replace(value.clone()).is_some() {
                return Err(SolverError::InvalidInput(format!(
                    "parameter {name} fixed twice"
                )));
            }
        }
        if let Some(index) = fixed.iter().position(Option::is_none) {
            return Err(SolverError::InvalidInput(format!(
                "an explicit sample fixes every parameter ({} is free)",
                names[index]
            )));
        }
        let field = Zp64::new(prime);
        let unlucky = |phase| SolverError::UnluckyBoxSample { phase };
        let mut parameters = Vec::with_capacity(fixed.len());
        for value in &fixed {
            let value = value.as_ref().expect("checked above");
            parameters.push(rational_image(value, &field).ok_or_else(|| unlucky(BoxPhase::Conditions))?);
        }
        let factory = ZpRowFactory::at_parameters(
            &self.sources,
            self.arity,
            self.order.clone(),
            self.router.clone(),
            prime,
            &parameters,
            // The same (no) extra conditions as the session's factories.
            &[],
        )?;
        // Rows at the point, in selection order, on the session pool.
        let rows: Vec<Vec<super::super::super::Term<N, super::super::rows::Zp>>> =
            self.pool.install(|| {
                selection
                    .rows
                    .par_iter()
                    .map(|(seed, source)| factory.row(seed, *source))
                    .collect::<Result<_, SolverError>>()
            })?;
        let mut routes = Vec::with_capacity(targets.len());
        for target in targets {
            let mut route = Vec::new();
            for (image, value) in factory.route_image(target)? {
                route.push((Integral::numeric(image)?, value));
            }
            routes.push(route);
        }
        let rows_seconds = started.elapsed().as_secs_f64();
        // Columns: every integral of the rows, pivots, masters, demand and routes, hardest first.
        let order = self.order.clone();
        let mut columns: Vec<Integral<N>> = self.pool.install(|| {
            let mut columns: Vec<Integral<N>> = rows
                .par_iter()
                .flat_map_iter(|row| row.iter().map(|term| term.integral))
                .collect();
            columns.extend_from_slice(&selection.pivots);
            columns.extend_from_slice(&selection.masters);
            columns.extend_from_slice(&selection.demand);
            for route in &routes {
                columns.extend(route.iter().map(|(integral, _)| *integral));
            }
            columns.par_sort_unstable_by(|left, right| order.compare(left, right));
            columns
        });
        columns.dedup_by(|a, b| order.compare(a, b) == std::cmp::Ordering::Equal);
        let index = |integral: &Integral<N>| -> u32 {
            columns
                .binary_search_by(|column| order.compare(column, integral))
                .expect("every row, pivot, master, demand and route integral is a column")
                as u32
        };
        let kernel_rows: Vec<Vec<(u32, super::super::rows::Zp)>> = self.pool.install(|| {
            rows.par_iter()
                .map(|row| row.iter().map(|term| (index(&term.integral), term.coefficient)).collect())
                .collect()
        });
        let terms: usize = kernel_rows.iter().map(Vec::len).sum();
        // The reference needs the rows by integral; without it they are dropped now.
        let reference_rows = if reference { Some(rows) } else { drop(rows); None };
        let kernel_routes: Vec<Vec<(u32, super::super::rows::Zp)>> = routes
            .iter()
            .map(|route| route.iter().map(|(integral, value)| (index(integral), *value)).collect())
            .collect();
        let pivots: Vec<u32> = selection.pivots.iter().map(index).collect();
        let mut master_columns: Vec<u32> = selection.masters.iter().map(index).collect();
        master_columns.sort_unstable();
        let masters: Vec<Integral<N>> = master_columns
            .iter()
            .map(|&column| columns[column as usize])
            .collect();
        let shape = probe::KernelShape {
            ncols: columns.len(),
            pivots: &pivots,
            masters: &master_columns,
            full: selection.acceptance_order,
        };
        let index_seconds = started.elapsed().as_secs_f64() - rows_seconds;
        let failure = |failure: probe::LaneFailure| {
            unlucky(match failure {
                probe::LaneFailure::Pole => BoxPhase::Conditions,
                probe::LaneFailure::Master => BoxPhase::MasterTest,
                _ => BoxPhase::Replay,
            })
        };
        let clock = std::time::Instant::now();
        let kernel = probe::zp_kernel(&field, &shape, &kernel_rows, &kernel_routes).map_err(failure)?;
        let kernel_seconds = clock.elapsed().as_secs_f64();
        drop(kernel_rows);
        let mut reference_seconds = None;
        if let Some(rows) = reference_rows {
            let clock = std::time::Instant::now();
            let reference = probe::reference_values(
                &self.order,
                selection.acceptance_order,
                &field,
                &rows,
                &selection.pivots,
                &masters,
                &routes,
            )
            .map_err(failure)?;
            reference_seconds = Some(clock.elapsed().as_secs_f64());
            if kernel != reference {
                return Err(SolverError::Certification(format!(
                    "explicit sample at prime {prime}: bunch kernel and reference elimination disagree (rows modulo the prime)"
                )));
            }
        }
        if progress {
            eprintln!(
                "[sector-box] explicit sample (rows mod p at the point) at prime {prime}: rows {rows_seconds:.2}s ({} rows, {terms} terms, {} columns), index {index_seconds:.2}s, kernel {kernel_seconds:.2}s, reference {}",
                pivots.len(),
                columns.len(),
                reference_seconds.map_or_else(|| "off".to_string(), |seconds| format!("{seconds:.2}s")),
            );
        }
        let values: Vec<u64> = kernel.iter().map(|value| field.from_element(value)).collect();
        Ok(ExplicitTable {
            sample: sample.clone(),
            targets: targets.to_vec(),
            values: split_rows(values, targets.len(), masters.len()),
            masters: masters.iter().map(powers).collect(),
        })
    }

    /// Materialise `targets` (each must have been demanded by
    /// [`Self::extend`]) in `lane`, as RustRed rules: one numeric rule per
    /// target that is not a master, with the coefficient denominators as
    /// nonzero conditions. The rules hold only at the `fixed` values, which
    /// [`BoxRules`] records and checks ([`BoxRules::at`]).
    pub fn materialize(
        &mut self,
        targets: &[[i16; N]],
        fixed: &ParameterAssignment,
        lane: &Lane,
    ) -> Result<BoxRules, SolverError> {
        let mut values = Vec::with_capacity(fixed.values.len());
        for (name, coefficient) in &fixed.values {
            values.push((name.clone(), constant_rational(name, coefficient)?));
        }
        match lane {
            Lane::FiniteField(options) => self
                .materialize_ff(targets, &values, options)?
                .to_rules(self.family.coefficient_context()),
            Lane::Exact => self.materialize_exact(targets, &values)?.to_rules(),
        }
    }

    /// The exact lane: replay the selected rows over Q(free parameters)
    /// with `fixed` substituted, require every modular pivot, and
    /// back-substitute on the closure of the targets. Any number of free
    /// parameters; the authority the finite-field lane is compared with.
    ///
    /// Errors: as [`Self::probe_explicit`] for a bad request;
    /// [`SolverError::ExactReplay`] when the fixed values are special (a
    /// pole of a row coefficient or a vanishing modular pivot).
    pub fn materialize_exact(
        &mut self,
        targets: &[[i16; N]],
        fixed: &[(String, Rational)],
    ) -> Result<ExactSolution<N>, SolverError> {
        let (request, masters) = self.lane_request(targets, fixed)?;
        let result = exact::solve_exact(&request)?;
        let names = self.family.coefficient_context().parameter_names().to_vec();
        let mut fixed = Vec::new();
        let mut free = Vec::new();
        for (value, name) in request.fixed.iter().zip(&names) {
            match value {
                Some(value) => fixed.push((name.clone(), value.clone())),
                None => free.push(name.clone()),
            }
        }
        Ok(ExactSolution {
            parameters: names,
            fixed,
            free,
            targets: targets.to_vec(),
            coefficients: split_rows(result.coefficients, targets.len(), masters.len()),
            masters,
            rows: result.rows,
            seconds: result.seconds,
            arity: self.arity,
        })
    }

    /// Certify a finite-field solution against the recorded rows of this
    /// session: that `route(target) - sum_m c_m master_m` lies in the span
    /// of the selected rows, for every target.
    ///
    /// - `prime = None`: exactly over Q(free parameter), with the exact rows.
    ///   These are the rows the exact lane instantiates, so this certificate
    ///   is independent of the finite-field lane but not of the exact lane.
    /// - `prime = Some(p)`: modulo `p` at a random value of the free
    ///   parameter drawn from `seed`, with the rows produced by the modular
    ///   pass's template compiler at that point (independent of the exact
    ///   instantiation, the probe kernel and the reconstruction). A special
    ///   point (a row that loses its modular pivot there, or a pole of the
    ///   point or of a coefficient) is not evidence against the reduction: it
    ///   is retried at another point, up to [`CERTIFICATE_POINTS`] points. `p` must
    ///   be an odd prime below `2^63` that the solution's reconstruction
    ///   neither lifted over nor was verified at; [`DEFAULT_CERTIFICATE_PRIME`]
    ///   always is.
    ///
    /// This verifies the reduction; it does not prove that the masters are
    /// independent.
    ///
    /// Errors: [`SolverError::InvalidInput`] for a solution that does not
    /// belong to this session (parameters, arity, targets not demanded,
    /// masters, shape) or a refused prime; [`SolverError::UnluckyBoxSample`]
    /// when all [`CERTIFICATE_POINTS`] points were special (no verdict);
    /// [`SolverError::Certification`] only when a reduction is not in the
    /// span, i.e. the reduction is refuted.
    pub fn certify(
        &mut self,
        solution: &BoxSolution<N>,
        prime: Option<u64>,
        seed: u64,
    ) -> Result<BoxCertificate, SolverError> {
        let (request, variable) = self.certificate_request(solution, prime)?;
        let Some(prime) = prime else {
            return self.certify_exactly(solution, &request, variable);
        };
        let mut rng = rand::rngs::StdRng::seed_from_u64(seed ^ prime);
        let mut special = None;
        for _ in 0..CERTIFICATE_POINTS {
            let x = Rational::from(Integer::from(rng.random_range(1..prime)));
            match self.certify_point(solution, &request, variable, prime, &x) {
                Err(error @ SolverError::UnluckyBoxSample { .. }) => special = Some(error),
                result => return result,
            }
        }
        Err(special.expect("CERTIFICATE_POINTS > 0"))
    }

    /// Test hook: the probabilistic certificate at one explicit value `x`
    /// of the free parameter, with the same validation as [`Self::certify`]
    /// and no retry.
    #[doc(hidden)]
    pub fn certify_at_point(
        &mut self,
        solution: &BoxSolution<N>,
        prime: u64,
        x: &Rational,
    ) -> Result<BoxCertificate, SolverError> {
        let (request, variable) = self.certificate_request(solution, Some(prime))?;
        self.certify_point(solution, &request, variable, prime, x)
    }

    /// Validation shared by the certificates: the solution belongs to this
    /// session, the prime is allowed. Returns the lane request and the
    /// coefficient variable of the free parameter.
    fn certificate_request(
        &mut self,
        solution: &BoxSolution<N>,
        prime: Option<u64>,
    ) -> Result<(LaneRequest<N>, usize), SolverError> {
        solution.check_shape()?;
        let context = self.family.coefficient_context().clone();
        if solution.parameters != context.parameter_names() || solution.arity != self.arity {
            return Err(SolverError::InvalidInput(
                "the solution's parameters or arity are not the session family's".into(),
            ));
        }
        if let Some(prime) = prime {
            if !is_odd_prime_below_2_63(prime) {
                return Err(SolverError::InvalidInput(format!(
                    "certificate prime {prime} is not an odd prime below 2^63"
                )));
            }
            if solution.reconstruction_primes().contains(&prime)
                || solution.verification_primes().contains(&prime)
            {
                return Err(SolverError::InvalidInput(format!(
                    "certificate prime {prime} was used by the solution's reconstruction; a certificate needs an independent prime (e.g. DEFAULT_CERTIFICATE_PRIME)"
                )));
            }
        }
        let (request, masters) = self.lane_request(&solution.targets, &solution.fixed)?;
        if masters != solution.masters {
            return Err(SolverError::InvalidInput(
                "the solution's masters are not the session's".into(),
            ));
        }
        let variable = context
            .parameter_names()
            .iter()
            .position(|name| *name == solution.free)
            .ok_or_else(|| {
                SolverError::InvalidInput(format!("unknown free parameter {}", solution.free))
            })?;
        if request.free() != [variable] {
            return Err(SolverError::InvalidInput(
                "a finite-field solution fixes every parameter but its free one".into(),
            ));
        }
        Ok((request, variable))
    }

    /// The exact certificate over Q(free parameter).
    fn certify_exactly(
        &self,
        solution: &BoxSolution<N>,
        request: &LaneRequest<N>,
        variable: usize,
    ) -> Result<BoxCertificate, SolverError> {
        let context = self.family.coefficient_context();
        let coefficients: Vec<Vec<Coefficient>> = solution
            .coefficients
            .iter()
            .map(|row| {
                row.iter()
                    .map(|function| coefficient_of(function, context, variable))
                    .collect()
            })
            .collect();
        exact::certify_exact(request, &coefficients)
    }

    /// The probabilistic certificate at `prime` and the free-parameter
    /// value `x`; a special point is [`SolverError::UnluckyBoxSample`].
    fn certify_point(
        &self,
        solution: &BoxSolution<N>,
        request: &LaneRequest<N>,
        variable: usize,
        prime: u64,
        x: &Rational,
    ) -> Result<BoxCertificate, SolverError> {
        let field = Zp64::new(prime);
        let unlucky = || SolverError::UnluckyBoxSample {
            phase: BoxPhase::Conditions,
        };
        let mut parameters = Vec::with_capacity(request.fixed.len());
        for (index, value) in request.fixed.iter().enumerate() {
            // `request.free() == [variable]`: every other value is fixed.
            let value = value.as_ref().unwrap_or(x);
            debug_assert!(index == variable || request.fixed[index].is_some());
            parameters.push(rational_image(value, &field).ok_or_else(unlucky)?);
        }
        let factory = ZpRowFactory::at_parameters(
            &self.sources,
            self.arity,
            self.order.clone(),
            self.router.clone(),
            prime,
            &parameters,
            // The same (no) extra conditions as the session's factories.
            &[],
        )?;
        let selection = self
            .selection
            .as_ref()
            .expect("lane_request checked the selection");
        let system = &request.system;
        let column = |integral: &Integral<N>| -> Result<u32, SolverError> {
            system
                .column_index(integral)
                .map(|index| index as u32)
                .ok_or_else(|| {
                    SolverError::Certification(format!(
                        "integral {:?} of the certificate rows is not a system column",
                        powers(integral)
                    ))
                })
        };
        let mut rows = Vec::with_capacity(selection.rows.len());
        for (seed_powers, source) in &selection.rows {
            let mut row = Vec::new();
            for term in factory.row(seed_powers, *source)? {
                row.push((column(&term.integral)?, term.coefficient));
            }
            rows.push(row);
        }
        let mut routes = Vec::with_capacity(solution.targets.len());
        for target in &solution.targets {
            let mut route = Vec::new();
            for (image, value) in factory.route_image(target)? {
                route.push((column(&Integral::numeric(image)?)?, value));
            }
            routes.push(route);
        }
        exact::certify_probabilistic(request, &field, &rows, &routes, &solution.coefficients, x)
    }

    /// The `family` block of exchange files written from this session
    /// (family fingerprint, arity and router fingerprint).
    pub fn harness_family(&self) -> HarnessFamily {
        HarnessFamily {
            name: self.family.name().to_string(),
            arity: self.arity,
            fingerprint: self.family.fingerprint().to_string(),
            router_fingerprint: Some(hex(&self.router.fingerprint())),
            legacy_router_fingerprints: self.router.legacy_fingerprints().iter().map(hex).collect(),
        }
    }

    /// The finite-field lane: replay the selected rows at points of the
    /// single free parameter modulo word-size primes and reconstruct every
    /// `(target, master)` coefficient over Q, verified at a fresh prime
    /// with the independent reference elimination. `fixed` gives exact
    /// values of every other family parameter. Every target must have been
    /// demanded by [`Self::extend`].
    ///
    /// The result does not depend on the worker count. With
    /// `options.checkpoint_dir` the probe values are logged per prime and a
    /// resumed call replays them; the log is bound to the family, the
    /// routing, the column order, the selection, the request, the point
    /// stream and the fault injection.
    ///
    /// Errors: [`SolverError::InvalidInput`] for a bad request (as for
    /// [`Self::probe_explicit`], or not exactly one free parameter, a bunch
    /// size outside 1, 2, 4, 8, 16, no verification, an unusable checkpoint
    /// directory); [`SolverError::Certification`] when the prime or point
    /// budget is exhausted or the fresh-prime verification keeps failing;
    /// [`SolverError::UnluckyBoxSample`] when no fresh verification point is
    /// usable.
    pub fn materialize_ff(
        &mut self,
        targets: &[[i16; N]],
        fixed: &[(String, Rational)],
        options: &FfOptions,
    ) -> Result<BoxSolution<N>, SolverError> {
        let built = std::time::Instant::now();
        let (request, masters) = self.lane_request(targets, fixed)?;
        let build_seconds = built.elapsed().as_secs_f64();
        let names = self.family.coefficient_context().parameter_names().to_vec();
        let free = request.free();
        if free.len() != 1 {
            return Err(SolverError::InvalidInput(format!(
                "the univariate finite-field lane needs exactly one free parameter, got {}",
                free.len()
            )));
        }
        let key = self.session_key();
        let workers = self.options.workers.max(1);
        let (functions, mut report) = self
            .pool
            .install(|| ff::reconstruct(&request, options, workers, &key))?;
        report.build_seconds = build_seconds;
        let selection = self
            .selection
            .as_ref()
            .expect("lane_request checked the selection");
        let unseeded_master_sectors = masters
            .iter()
            .map(integral_bits)
            .filter(|bits| !self.boxes.contains_key(bits))
            .map(|bits| bits as u32)
            .collect();
        let fixed = request
            .fixed
            .iter()
            .zip(&names)
            .filter_map(|(value, name)| Some((name.clone(), value.clone()?)))
            .collect();
        Ok(BoxSolution {
            free: names[free[0]].clone(),
            parameters: names,
            fixed,
            targets: targets.to_vec(),
            coefficients: split_rows(functions, targets.len(), masters.len()),
            masters,
            report,
            provenance: BoxProvenance {
                selected_hash: selection.selected_hash.clone(),
                master_hash: selection.master_hash.clone(),
                unseeded_master_sectors,
            },
            arity: self.arity,
        })
    }

    /// Binds probe logs to the family, the routing, the column order and
    /// the selection.
    fn session_key(&self) -> Vec<u8> {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"rustred-sector-box-session-v1\0");
        hasher.update(self.family.fingerprint().as_bytes());
        hasher.update(&self.router.fingerprint());
        hasher.update(self.order.fingerprint());
        if let Some(selection) = &self.selection {
            hasher.update(selection.selected_hash.as_bytes());
            hasher.update(selection.master_hash.as_bytes());
        }
        hasher.finalize().as_bytes().to_vec()
    }

    /// The exact selected system and the target routes, with `fixed`
    /// parameter values; returns the request and the masters (column order).
    pub(super) fn lane_request(
        &mut self,
        targets: &[[i16; N]],
        fixed: &[(String, Rational)],
    ) -> Result<(LaneRequest<N>, Vec<[i16; N]>), SolverError> {
        let selection = self.selection.as_ref().ok_or_else(|| {
            SolverError::InvalidInput(
                "materialisation needs a modular selection; extend first".into(),
            )
        })?;
        for values in targets {
            self.check_powers(values)?;
            for key in self.factory.route_keys(values)? {
                if !self.demand.contains(&key) {
                    return Err(SolverError::InvalidInput(format!(
                        "target {values:?} was not demanded (route key {key:?}); extend first"
                    )));
                }
            }
        }
        let context = self.family.coefficient_context().clone();
        let names = context.parameter_names();
        let mut fixed_values: Vec<Option<Rational>> = vec![None; names.len()];
        for (name, value) in fixed {
            let index = names
                .iter()
                .position(|candidate| candidate == name)
                .ok_or_else(|| {
                    SolverError::InvalidInput(format!("unknown family parameter {name}"))
                })?;
            if fixed_values[index].replace(value.clone()).is_some() {
                return Err(SolverError::InvalidInput(format!(
                    "parameter {name} fixed twice"
                )));
            }
        }
        let builder = ExactRowBuilder::new(
            &self.sources,
            &self.factory,
            &*self.router,
            &self.order,
            &context,
        )?;
        let mut target_terms = Vec::with_capacity(targets.len());
        for target in targets {
            target_terms.push(builder.target_route(target)?);
        }
        // The exact system depends only on the selection and the column
        // order, so it is reused across calls (e.g. one call per value of a
        // fixed parameter).
        let cache_key = format!(
            "{}:{}:{}",
            selection.selected_hash,
            selection.master_hash,
            blake3::hash(self.order.fingerprint()).to_hex()
        );
        let system = match &self.exact_system {
            Some((key, system)) if *key == cache_key => system.clone(),
            _ => {
                let order = self.order.clone();
                let system = Arc::new(self.pool.install(|| builder.system(selection, order))?);
                self.exact_system = Some((cache_key, system.clone()));
                system
            }
        };
        // Every route term is a demanded representative integral, hence a
        // column of the system.
        let mut routes = Vec::with_capacity(target_terms.len());
        for terms in target_terms {
            let mut route = Vec::with_capacity(terms.len());
            for (integral, coefficient) in terms {
                let column = system.column_index(&integral).ok_or_else(|| {
                    SolverError::InvalidInput(format!(
                        "route term {:?} is not a column of the selected system",
                        powers(&integral)
                    ))
                })?;
                route.push((column as u32, coefficient));
            }
            routes.push(route);
        }
        let masters = system
            .masters
            .iter()
            .map(|&column| powers(&system.columns[column as usize]))
            .collect();
        Ok((
            LaneRequest {
                system,
                targets: targets.to_vec(),
                routes,
                fixed: fixed_values,
            },
            masters,
        ))
    }
}

/// Row-major `targets x masters` values as one row per target.
fn split_rows<T: Clone>(values: Vec<T>, targets: usize, masters: usize) -> Vec<Vec<T>> {
    if masters == 0 {
        return vec![Vec::new(); targets];
    }
    debug_assert_eq!(values.len(), targets * masters);
    values.chunks(masters).map(<[T]>::to_vec).collect()
}

fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
pub(crate) mod tests;
