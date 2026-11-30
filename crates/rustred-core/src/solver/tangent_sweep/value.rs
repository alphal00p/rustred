//! One value of a sum on fixed independent terminals, and its reconstruction
//! from many values.

use std::sync::{Arc, Mutex};

use rayon::prelude::*;

use crate::algebra::reconstruct::{BlackBox, PrimeBlackBox, ProbeFailure, ProbeResult};
use crate::family::IntegralFamily;

use super::super::SolverError;
use super::basis::{Expressed, TerminalBasis};
use super::boxes::BoxRules;
use super::cache::{SweepCache, SweepCacheOptions, SweepCacheStatistics};
use super::certificate::CertificateOptions;
use super::point::SweepPoint;
use super::sweep::{
    Demand, NullRows, SweepOptions, SweepResult, Terminals, fields_of, sectors, sweep,
};

/// How a value finds the relations among its terminals: a second sweep, of a
/// low degree, whose right-hand sides are zero.
#[derive(Clone, Debug)]
pub struct RelationOptions {
    /// Random identities at every sector ([`NullRows::everywhere`] is implied).
    pub nulls: NullRows,
    /// Terminals that are reduced again, with the rules of the relation sweep:
    /// a terminal at the edge of the box of its sector is one of a larger box.
    pub again: Vec<Vec<i16>>,
    pub rules: BoxRules,
    pub certificate: Option<CertificateOptions>,
}

impl Default for RelationOptions {
    fn default() -> Self {
        Self {
            nulls: NullRows {
                count: 32,
                everywhere: true,
                ..NullRows::default()
            },
            again: Vec::new(),
            rules: BoxRules::measured(),
            certificate: None,
        }
    }
}

/// The relations among the terminals at one point: sums of terminals that are
/// zero, and the sweep that found them.
pub fn relations(
    family: &IntegralFamily,
    point: &SweepPoint,
    options: &SweepOptions,
    relations: &RelationOptions,
) -> Result<(Vec<Terminals>, SweepResult), SolverError> {
    let prime = point.prime();
    let again: Vec<Demand> = relations
        .again
        .iter()
        .map(|terminal| vec![(terminal.clone(), 1)])
        .collect();
    let result = sweep(
        family,
        point,
        &again,
        &SweepOptions {
            top: options.top.clone(),
            min_lines: options.min_lines,
            rules: relations.rules.clone(),
            cut: options.cut.clone(),
            workers: options.workers,
            cache: options.cache.clone(),
            class: "relations-".into(),
            learn: options.learn,
            checkpoints: None,
            certificate: relations.certificate.clone(),
            replay_relations: options.replay_relations,
            seed: options.seed,
            nulls: NullRows {
                everywhere: true,
                ..relations.nulls.clone()
            },
            fault: None,
        },
    )?;
    let mut found = result.terminals.clone();
    for (sum, terminal) in found.iter_mut().zip(&relations.again) {
        // terminal - its reduction = 0
        let entry = sum.entry(terminal.clone()).or_insert(0);
        *entry = if *entry == 0 { prime - 1 } else { *entry - 1 };
        sum.retain(|_, value| *value != 0);
    }
    Ok((found, result))
}

/// A value on fixed independent terminals.
#[derive(Clone, Debug)]
pub struct SweepValue {
    pub expressed: Expressed,
    /// The sweep of the demands.
    pub sweep: SweepResult,
    /// The sweep of the relations.
    pub relations: SweepResult,
}

/// Reduce the demands to the terminals of `basis`.
pub fn value(
    family: &IntegralFamily,
    point: &SweepPoint,
    demands: &[Demand],
    basis: &TerminalBasis,
    options: &SweepOptions,
    relation_options: &RelationOptions,
) -> Result<SweepValue, SolverError> {
    if options.nulls.count > 0 {
        return Err(SolverError::InvalidInput(
            "a value finds its relations in a sweep of their own".into(),
        ));
    }
    let result = sweep(family, point, demands, options)?;
    let (found, relation_sweep) = relations(family, point, options, relation_options)?;
    let expressed = basis.express(point.prime(), &result.terminals, &found)?;
    Ok(SweepValue {
        expressed,
        sweep: result,
        relations: relation_sweep,
    })
}

/// The demands at a point (their coefficients may depend on the dimension).
pub type DemandAt = Arc<dyn Fn(&SweepPoint) -> Result<Vec<Demand>, SolverError> + Send + Sync>;

/// The coefficients of sums on fixed independent terminals, as functions of one
/// parameter of the family: a black box for
/// [`reconstruct_univariate`](crate::algebra::reconstruct::reconstruct_univariate).
///
/// The fields of the sectors are made once per prime and kept; the structures
/// must be known ([`SweepOptions::learn`] is off: a learn at every point would
/// waste most of the work).
pub struct SweepFunction {
    family: Arc<IntegralFamily>,
    variable: String,
    demands: DemandAt,
    sums: usize,
    basis: TerminalBasis,
    options: SweepOptions,
    relations: RelationOptions,
    cache: SweepCacheOptions,
    error: Arc<Mutex<Option<String>>>,
    hook: Option<ValueHook>,
}

/// Called after every value: prime, parameter, the value and its wall seconds.
pub type ValueHook = Arc<dyn Fn(u64, u64, &SweepValue, f64) + Send + Sync>;

impl SweepFunction {
    /// `sums` is the number of right-hand sides of `demands`. The sweeps run in
    /// the caller's thread pool; `options.cache` is ignored, every prime has
    /// its own cache with the structures of `cache`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        family: Arc<IntegralFamily>,
        variable: &str,
        demands: DemandAt,
        sums: usize,
        basis: TerminalBasis,
        options: SweepOptions,
        relations: RelationOptions,
        cache: SweepCacheOptions,
    ) -> Result<Self, SolverError> {
        if cache.structures.is_none() {
            return Err(SolverError::InvalidInput(
                "a reconstruction needs the structures of its sectors".into(),
            ));
        }
        Ok(Self {
            family,
            variable: variable.into(),
            demands,
            sums,
            basis,
            options,
            relations,
            cache: SweepCacheOptions {
                keep_fields: true,
                ..cache
            },
            error: Arc::new(Mutex::new(None)),
            hook: None,
        })
    }

    /// Call `hook` after every value.
    pub fn with_hook(mut self, hook: ValueHook) -> Self {
        self.hook = Some(hook);
        self
    }

    pub fn basis(&self) -> &TerminalBasis {
        &self.basis
    }

    /// A cache with the fields of all sectors at a prime. (Values that run in
    /// parallel would each generate the same ones.)
    fn prepare(&self, prime: u64) -> Result<Arc<SweepCache>, SolverError> {
        let cache = SweepCache::new(&self.family, self.cache.clone())?;
        // The fields do not depend on the parameter.
        let point = SweepPoint::new(&self.family, prime, &[(&self.variable, 2)])?;
        let slots = self.family.denominator_count();
        sectors(&self.options, &cache)?
            .into_par_iter()
            .try_for_each(|mask| {
                let lines: Vec<usize> = (0..slots).filter(|slot| mask >> slot & 1 == 1).collect();
                fields_of(&cache, &self.family, &point, &lines).map(|_| ())
            })?;
        Ok(Arc::new(cache))
    }

    /// The first error of a value that is not an unlucky point. A
    /// reconstruction that met one must not be trusted to have tried enough
    /// points; its functions are verified as always.
    pub fn error(&self) -> Option<String> {
        self.error.lock().expect("error").clone()
    }
}

/// A [`SweepFunction`] at one prime.
pub struct SweepFunctionAtPrime {
    family: Arc<IntegralFamily>,
    prime: u64,
    variable: String,
    demands: DemandAt,
    sums: usize,
    basis: TerminalBasis,
    options: SweepOptions,
    relations: RelationOptions,
    cache: Arc<SweepCache>,
    error: Arc<Mutex<Option<String>>>,
    hook: Option<ValueHook>,
}

impl SweepFunctionAtPrime {
    pub fn statistics(&self) -> SweepCacheStatistics {
        self.cache.statistics()
    }

    /// The coefficients at one value of the parameter.
    pub fn value(&self, x: u64) -> Result<SweepValue, SolverError> {
        let point = SweepPoint::new(&self.family, self.prime, &[(&self.variable, x)])?;
        let demands = (self.demands)(&point)?;
        if demands.len() != self.sums {
            return Err(SolverError::InvalidInput(format!(
                "{} demands, expected {}",
                demands.len(),
                self.sums
            )));
        }
        value(
            &self.family,
            &point,
            &demands,
            &self.basis,
            &self.options,
            &self.relations,
        )
    }
}

impl BlackBox for SweepFunction {
    type Prime = SweepFunctionAtPrime;

    fn outputs(&self) -> usize {
        self.sums * self.basis.terminals().len()
    }

    fn at_prime(&self, prime: u64) -> Option<SweepFunctionAtPrime> {
        let cache = match self.prepare(prime) {
            Ok(cache) => cache,
            Err(error) => {
                self.error
                    .lock()
                    .expect("error")
                    .get_or_insert(format!("prime {prime}: {error}"));
                return None;
            }
        };
        Some(SweepFunctionAtPrime {
            family: self.family.clone(),
            prime,
            variable: self.variable.clone(),
            demands: self.demands.clone(),
            sums: self.sums,
            basis: self.basis.clone(),
            options: SweepOptions {
                cache: Some(cache.clone()),
                learn: false,
                ..self.options.clone()
            },
            relations: self.relations.clone(),
            cache,
            error: self.error.clone(),
            hook: self.hook.clone(),
        })
    }
}

impl PrimeBlackBox for SweepFunctionAtPrime {
    fn probe(&self, xs: &[u64]) -> Vec<ProbeResult> {
        xs.par_iter()
            .map(|&x| {
                let started = std::time::Instant::now();
                match self.value(x) {
                    Ok(value) => {
                        if let Some(hook) = &self.hook {
                            hook(self.prime, x, &value, started.elapsed().as_secs_f64());
                        }
                        Ok(value.expressed.coefficients.concat())
                    }
                    Err(SolverError::Certification(message))
                        if message.starts_with("replay refused") =>
                    {
                        Err(ProbeFailure("replay refused"))
                    }
                    Err(error) => {
                        self.error
                            .lock()
                            .expect("error")
                            .get_or_insert(format!("prime {}, {x}: {error}", self.prime));
                        Err(ProbeFailure("error"))
                    }
                }
            })
            .collect()
    }
}
