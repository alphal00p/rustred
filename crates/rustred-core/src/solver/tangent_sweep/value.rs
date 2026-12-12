//! One value of a sum on fixed independent terminals, and its reconstruction
//! from many values.

use std::sync::{Arc, Mutex};

use rayon::prelude::*;

use crate::algebra::reconstruct::{BlackBox, PrimeBlackBox, ProbeFailure, ProbeResult};
use crate::family::IntegralFamily;

use super::super::SolverError;
use super::basis::independent;
use super::basis::{Expressed, ExpressedSeries, TerminalBasis};
use super::boxes::BoxRules;
use super::cache::{SweepCache, SweepCacheOptions, SweepCacheStatistics};
use super::certificate::CertificateOptions;
use super::groups::{DotGroup, add_results, dot_groups, split};
use super::point::SweepPoint;
use super::structure::REFUSED;
use super::sweep::{
    Demand, FIELD_DEGREES, NullRows, SeriesOptions, SeriesResume, SweepFault, SweepOptions,
    SweepResult, Terminals, sectors, sweep_points,
};
use super::threads::with_threads;

/// How a value finds the relations among its terminals: a second sweep, of a
/// low degree, whose right-hand sides are zero.
#[derive(Clone, Debug)]
pub struct RelationOptions {
    /// Random identities at every sector ([`NullRows::everywhere`] is implied).
    pub nulls: NullRows,
    /// Terminals that are reduced again, with the rules of the relation sweep:
    /// a terminal at the edge of the box of its sector is one of a larger box.
    pub again: Vec<Vec<i16>>,
    /// Sweeps with different dotted lines, in place of [`NullRows::dots`]: one
    /// sweep for each list of lines and largest powers.
    pub groups: Vec<Vec<(usize, usize)>>,
    /// Sets of terminals that are reduced again in a sweep of their own, one per
    /// set, in boxes with all dotted lines of the set and the rules of the main
    /// sweep. A terminal with a dot on one more line opens the box of the others;
    /// the relations that a box of at most four dotted lines does not have come
    /// from several sets.
    pub raised: Vec<Vec<Vec<i16>>>,
    /// Null rows ([`NullRows::of_demands`]) in the sweep of every raised set.
    pub raised_nulls: usize,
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
            groups: Vec::new(),
            raised: Vec::new(),
            raised_nulls: 0,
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
    one(relations_at(
        family,
        std::slice::from_ref(point),
        options,
        relations,
    )?)
}

/// The only result of a list.
pub(super) fn one<T>(mut results: Vec<Result<T, SolverError>>) -> Result<T, SolverError> {
    results
        .pop()
        .unwrap_or_else(|| Err(SolverError::Certification("no result of a point".into())))
}

type Found = (Vec<Terminals>, SweepResult);

/// The relations of one group of dotted lines.
pub(super) struct GroupRelations {
    /// The terminals that were reduced again: their relations come first, then
    /// those of the null rows.
    pub(super) again: Vec<Vec<i16>>,
    pub(super) relations: Vec<Terminals>,
    pub(super) sweep: SweepResult,
}

impl GroupRelations {
    /// Null rows that brought no new relation (no limit without null rows). Random
    /// rows span all relations as soon as there are some of them.
    pub(super) fn surplus(&self, prime: u64) -> usize {
        if self.relations.len() == self.again.len() {
            return usize::MAX;
        }
        independent(prime, &self.relations)[self.again.len()..]
            .iter()
            .filter(|&&new| !new)
            .count()
    }
}

/// The relations of terminals that are reduced again, and of the null rows of
/// the options, at every point.
fn add_relations(
    family: &IntegralFamily,
    points: &[SweepPoint],
    all: &mut [Result<Vec<GroupRelations>, SolverError>],
    again: Vec<Vec<i16>>,
    options: &SweepOptions,
) -> Result<(), SolverError> {
    // A series sweep (T6): every terminal is the series `1 + 0 t + ...`.
    let orders = options.series.as_ref().map_or(1, |series| series.orders);
    let demands: Vec<Demand> = again
        .iter()
        .flat_map(|terminal| {
            (0..orders).map(move |order| match order {
                0 => vec![(terminal.clone(), 1)],
                _ => Demand::new(),
            })
        })
        .collect();
    let results = sweep_points(family, points, &vec![demands; points.len()], options)?;
    for ((all, result), point) in all.iter_mut().zip(results).zip(points) {
        let Ok(list) = all else {
            continue;
        };
        match result {
            Err(error) => *all = Err(error),
            Ok(sweep) => {
                let mut found = sweep.terminals.clone();
                for (sum, terminal) in found.iter_mut().step_by(orders).zip(&again) {
                    // terminal - its reduction = 0
                    let entry = sum.entry(terminal.clone()).or_insert(0);
                    *entry = match *entry {
                        0 => point.prime() - 1,
                        value => value - 1,
                    };
                    sum.retain(|_, value| *value != 0);
                }
                list.push(GroupRelations {
                    again: again.clone(),
                    relations: found,
                    sweep,
                });
            }
        }
    }
    Ok(())
}

/// The options of a relation sweep without null rows.
fn relation_sweep(options: &SweepOptions, relations: &RelationOptions) -> SweepOptions {
    SweepOptions {
        top: options.top.clone(),
        min_lines: options.min_lines,
        rules: relations.rules.clone(),
        box_dots: Vec::new(),
        cut: options.cut.clone(),
        workers: options.workers,
        cache: options.cache.clone(),
        class: "relations-".into(),
        base_class: None,
        learn: options.learn,
        checkpoints: None,
        certificate: relations.certificate,
        replay_relations: options.replay_relations,
        seed: options.seed,
        nulls: NullRows::default(),
        fault: None,
        series: options.series.clone(),
        prefetch_fields: options.prefetch_fields,
        resume: options.resume.clone(),
    }
}

/// The relation sweeps of the groups, per point.
pub(super) fn group_relations(
    family: &IntegralFamily,
    points: &[SweepPoint],
    options: &SweepOptions,
    relations: &RelationOptions,
) -> Result<Vec<Result<Vec<GroupRelations>, SolverError>>, SolverError> {
    let groups: Vec<DotGroup> = match &relations.groups[..] {
        [] => vec![DotGroup {
            dots: relations.nulls.dots.clone(),
        }],
        groups => groups
            .iter()
            .map(|dots| DotGroup { dots: dots.clone() })
            .collect(),
    };
    let mut all: Vec<Result<Vec<GroupRelations>, SolverError>> =
        points.iter().map(|_| Ok(Vec::new())).collect();
    let base = relation_sweep(options, relations);
    for (index, group) in groups.iter().enumerate() {
        // A terminal belongs to the first group that holds its dotted lines; a
        // single group takes all terminals.
        let again: Vec<Vec<i16>> = relations
            .again
            .iter()
            .filter(|terminal| {
                groups.len() == 1
                    || groups.iter().position(|group| group.holds(terminal)) == Some(index)
            })
            .cloned()
            .collect();
        let sweep = SweepOptions {
            nulls: NullRows {
                everywhere: true,
                dots: group.dots.clone(),
                ..relations.nulls.clone()
            },
            ..base.clone()
        };
        add_relations(family, points, &mut all, again, &sweep)?;
    }
    Ok(all)
}

/// The same sweep with null rows ([`NullRows::of_demands`]). Its sectors can get
/// higher degrees: their structures are kept apart.
pub(super) fn with_nulls(options: SweepOptions, count: usize) -> SweepOptions {
    if count == 0 {
        return options;
    }
    SweepOptions {
        class: format!("{}nulls-", options.class),
        base_class: Some(options.class.clone()),
        nulls: NullRows::of_demands(count),
        ..options
    }
}

/// The sweeps of the raised sets, per point.
pub(super) fn raised_relations(
    family: &IntegralFamily,
    points: &[SweepPoint],
    options: &SweepOptions,
    relations: &RelationOptions,
) -> Result<Vec<Result<Vec<GroupRelations>, SolverError>>, SolverError> {
    let mut all: Vec<Result<Vec<GroupRelations>, SolverError>> =
        points.iter().map(|_| Ok(Vec::new())).collect();
    let sweep = SweepOptions {
        rules: options.rules.clone(),
        class: "raised-".into(),
        ..relation_sweep(options, relations)
    };
    let sweep = with_nulls(sweep, relations.raised_nulls);
    for set in &relations.raised {
        add_relations(family, points, &mut all, set.clone(), &sweep)?;
    }
    Ok(all)
}

/// [`relations`] at several points of one prime.
fn relations_at(
    family: &IntegralFamily,
    points: &[SweepPoint],
    options: &SweepOptions,
    relations: &RelationOptions,
) -> Result<Vec<Result<Found, SolverError>>, SolverError> {
    let raised = raised_relations(family, points, options, relations)?;
    Ok(group_relations(family, points, options, relations)?
        .into_iter()
        .zip(raised)
        .map(|(groups, raised)| {
            let mut groups = groups?.into_iter().chain(raised?);
            let first = groups
                .next()
                .ok_or_else(|| SolverError::Certification("internal: no group".into()))?;
            let (mut all, mut sweep) = (first.relations, first.sweep);
            for group in groups {
                all.extend(group.relations);
                sweep.join_report(group.sweep);
            }
            Ok((all, sweep))
        })
        .collect())
}

/// Sweeps of sums with any number of dotted lines: in groups ([`dot_groups`])
/// whose terminals are added.
pub(super) fn sweep_in_groups(
    family: &IntegralFamily,
    points: &[SweepPoint],
    demands: &[Vec<Demand>],
    options: &SweepOptions,
) -> Result<Vec<Result<SweepResult, SolverError>>, SolverError> {
    // (Null rows of the groups are added like the sums: a sum of relations.)
    let groups = dot_groups(
        demands
            .iter()
            .flatten()
            .flatten()
            .map(|(integral, _)| integral.as_slice()),
    )?;
    if groups.len() == 1 {
        return sweep_points(family, points, demands, options);
    }
    let parts: Vec<Vec<Vec<Demand>>> = demands.iter().map(|d| split(&groups, d)).collect();
    let mut results: Vec<Vec<Result<SweepResult, SolverError>>> =
        points.iter().map(|_| Vec::new()).collect();
    for group in 0..groups.len() {
        let own: Vec<Vec<Demand>> = parts.iter().map(|parts| parts[group].clone()).collect();
        for (list, result) in results
            .iter_mut()
            .zip(sweep_points(family, points, &own, options)?)
        {
            list.push(result);
        }
    }
    Ok(results
        .into_iter()
        .zip(points)
        .map(|(parts, point)| add_results(point.prime(), parts))
        .collect())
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
    one(value_points(
        family,
        std::slice::from_ref(point),
        &[demands.to_vec()],
        basis,
        options,
        relation_options,
    )?)
}

/// What a value is made of, before it is written on a basis.
pub(super) struct Pieces {
    /// The sweep of the demands; its terminals are those of the sums only.
    pub(super) sweep: SweepResult,
    pub(super) relations: SweepResult,
    /// Sums of terminals that are zero: of the relation sweeps, then of the null
    /// rows of the sweep of the demands.
    pub(super) found: Vec<Terminals>,
}

pub(super) fn pieces(
    family: &IntegralFamily,
    points: &[SweepPoint],
    demands: &[Vec<Demand>],
    options: &SweepOptions,
    relation_options: &RelationOptions,
) -> Result<Vec<Result<Pieces, SolverError>>, SolverError> {
    if options.nulls.count > 0 && options.nulls.everywhere {
        return Err(SolverError::InvalidInput(
            "null rows everywhere belong into the relation sweep".into(),
        ));
    }
    let results = sweep_in_groups(family, points, demands, options)?;
    let found = relations_at(family, points, options, relation_options)?;
    Ok(results
        .into_iter()
        .zip(found)
        .zip(demands)
        .map(|((result, found), demands)| {
            let mut sweep = result?;
            let (mut found, relations) = found?;
            found.extend(sweep.terminals.split_off(demands.len()));
            Ok(Pieces {
                sweep,
                relations,
                found,
            })
        })
        .collect())
}

/// [`value`] at several points of one prime side by side ([`sweep_points`]).
pub fn value_points(
    family: &IntegralFamily,
    points: &[SweepPoint],
    demands: &[Vec<Demand>],
    basis: &TerminalBasis,
    options: &SweepOptions,
    relation_options: &RelationOptions,
) -> Result<Vec<Result<SweepValue, SolverError>>, SolverError> {
    Ok(pieces(family, points, demands, options, relation_options)?
        .into_iter()
        .zip(points)
        .map(|(pieces, point)| {
            let pieces = pieces?;
            let expressed = basis.express(point.prime(), &pieces.sweep.terminals, &pieces.found)?;
            Ok(SweepValue {
                expressed,
                sweep: pieces.sweep,
                relations: pieces.relations,
            })
        })
        .collect())
}

/// The demands at a point (their coefficients may depend on the dimension);
/// `None` at a pole of a coefficient.
pub type DemandAt =
    Arc<dyn Fn(&SweepPoint) -> Result<Option<Vec<Demand>>, SolverError> + Send + Sync>;

/// T6 batch 2: the demands at a point `d0` as truncated series in `t = d - d0` with
/// the given number of orders (right-hand side `m * orders + k` is order `k` of sum
/// `m`); `None` at a pole of a coefficient.
pub type DemandSeriesAt =
    Arc<dyn Fn(&SweepPoint, usize) -> Result<Option<Vec<Demand>>, SolverError> + Send + Sync>;

/// Test hook of [`SweepFunctionAtPrime::series`]: a fault that a check must see.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeriesValueFault {
    /// [`SweepOptions::fault`] of the series sweep of the demands.
    Sweep(SweepFault),
    /// Order 1 of the first relation that is not empty at order 0 (relation sweeps,
    /// then null rows) is changed by one.
    ChangedRelation,
}

/// T6 batch 2: the coefficients of the sums on a basis as truncated series in
/// `t = d - d0`, from ONE series sweep at `d0` ([`SweepFunctionAtPrime::series`]).
#[derive(Clone, Debug)]
pub struct SeriesValue {
    pub expressed: ExpressedSeries,
    /// The series sweep of the demands (its terminals are those of the sums only).
    pub sweep: SweepResult,
    /// The series sweeps of the relations.
    pub relations: SweepResult,
}

/// The coefficients of sums on fixed independent terminals, as functions of the
/// dimension, the only parameter of the family: a black box for
/// [`reconstruct_univariate`](crate::algebra::reconstruct::reconstruct_univariate).
///
/// The points of one bunch are swept side by side, so the fields and the rows of
/// a sector are made once per bunch (and kept between bunches with
/// [`SweepCacheOptions::keep_fields`]); the structures must be known ([`SweepOptions::learn`] is off: a learn at every point would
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
    series: Option<DemandSeriesAt>,
}

/// Called after every value: prime, parameter, the value and its share of the
/// wall seconds of its bunch.
pub type ValueHook = Arc<dyn Fn(u64, u64, &SweepValue, f64) + Send + Sync>;

impl SweepFunction {
    /// `sums` is the number of right-hand sides of `demands`. The sweeps run in
    /// `options.workers` threads; `options.cache` is ignored, every prime has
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
        // The points of a bunch share their fields: the parameter must enter
        // through the dimension alone.
        let at = |x: u64| SweepPoint::new(&family, (1 << 61) - 1, &[(variable, x)]);
        if at(1_000_003)?.kinematics() != at(2_000_003)?.kinematics() {
            return Err(SolverError::InvalidInput(format!(
                "the denominators or invariants of the family depend on {variable}: only functions of the dimension are supported"
            )));
        }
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
            cache,
            error: Arc::new(Mutex::new(None)),
            hook: None,
            series: None,
        })
    }

    /// Call `hook` after every value.
    pub fn with_hook(mut self, hook: ValueHook) -> Self {
        self.hook = Some(hook);
        self
    }

    /// T6 batch 2: the demands as series, for [`SweepFunctionAtPrime::series`].
    pub fn with_series(mut self, demands: DemandSeriesAt) -> Self {
        self.series = Some(demands);
        self
    }

    pub fn basis(&self) -> &TerminalBasis {
        &self.basis
    }

    /// A cache with the fields of all sectors at a prime, when they are kept or
    /// stored. (Bunches that run in parallel would each generate the same ones.)
    fn prepare(&self, prime: u64) -> Result<Arc<SweepCache>, SolverError> {
        let cache = SweepCache::new(&self.family, self.cache.clone())?;
        if !self.cache.keep_fields && self.cache.fields.is_none() {
            return Ok(Arc::new(cache));
        }
        // The fields do not depend on the parameter.
        let point = SweepPoint::new(&self.family, prime, &[(&self.variable, 2)])?;
        let slots = self.family.denominator_count();
        let sectors = sectors(&self.options, &cache)?;
        with_threads(self.options.workers, || {
            sectors.into_par_iter().try_for_each(|mask| {
                let lines: Vec<usize> = (0..slots).filter(|slot| mask >> slot & 1 == 1).collect();
                cache.prepare(&self.family, &point, &lines, FIELD_DEGREES)
            })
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
    series: Option<DemandSeriesAt>,
}

impl SweepFunctionAtPrime {
    pub fn statistics(&self) -> SweepCacheStatistics {
        self.cache.statistics()
    }

    pub fn prime(&self) -> u64 {
        self.prime
    }

    /// T6 batch 2: the coefficients as truncated series in `t = d - x` (orders
    /// `0..orders`) from one series sweep at `x` and the series sweeps of its
    /// relations, all with the fields of this prime. Every sector is solved once at
    /// `x`; the series sweeps have no certificate (it is per point). `expected` is
    /// the number of relations that eliminate a terminal at a scalar point of this
    /// prime: another number at `x` (a special point) is a refusal. `None` at a pole
    /// of a coefficient of the demands.
    pub fn series(
        &self,
        x: u64,
        orders: usize,
        block: usize,
        expected: Option<usize>,
        fault: Option<SeriesValueFault>,
    ) -> Result<Option<SeriesValue>, SolverError> {
        self.series_extending(x, orders, block, expected, fault, None)
    }

    /// [`Self::series`], whose sweeps extend those of an earlier call at the same `x`
    /// with fewer orders that `resume` keeps ([`super::sweep::SeriesResume`]): the
    /// same coefficients, only the new orders swept. The sweeps' costs are those of
    /// the orders swept.
    pub fn series_extending(
        &self,
        x: u64,
        orders: usize,
        block: usize,
        expected: Option<usize>,
        fault: Option<SeriesValueFault>,
        resume: Option<&Arc<SeriesResume>>,
    ) -> Result<Option<SeriesValue>, SolverError> {
        let demands = self.series.as_ref().ok_or_else(|| {
            SolverError::InvalidInput("a series value needs the demands as series".into())
        })?;
        let point = SweepPoint::new(&self.family, self.prime, &[(&self.variable, x)])?;
        let Some(demands) = demands(&point, orders)? else {
            return Ok(None);
        };
        if demands.len() != self.sums * orders {
            return Err(SolverError::InvalidInput(format!(
                "{} series right-hand sides, expected {} sums of {orders} orders",
                demands.len(),
                self.sums
            )));
        }
        let options = SweepOptions {
            series: Some(SeriesOptions {
                orders,
                push_block_width: block.max(1),
                chunk_orders: None,
            }),
            certificate: None,
            fault: match fault {
                Some(SeriesValueFault::Sweep(fault)) => Some(fault),
                _ => self.options.fault,
            },
            resume: resume.cloned(),
            ..self.options.clone()
        };
        let relations = RelationOptions {
            certificate: None,
            ..self.relations.clone()
        };
        let mut pieces = one(pieces(
            &self.family,
            std::slice::from_ref(&point),
            &[demands],
            &options,
            &relations,
        )?)?;
        if fault == Some(SeriesValueFault::ChangedRelation)
            && orders > 1
            && let Some((index, terminal)) = pieces
                .found
                .iter()
                .enumerate()
                .step_by(orders)
                .find_map(|(index, first)| first.keys().next().map(|key| (index, key.clone())))
        {
            let entry = pieces.found[index + 1].entry(terminal).or_insert(0);
            *entry = (*entry + 1) % self.prime;
        }
        let expressed = self.basis.express_series(
            self.prime,
            orders,
            &pieces.sweep.terminals,
            &pieces.found,
            self.options.seed ^ x,
            expected,
        )?;
        Ok(Some(SeriesValue {
            expressed,
            sweep: pieces.sweep,
            relations: pieces.relations,
        }))
    }

    /// The coefficients at several values of the parameter, `None` at a pole of
    /// the demand.
    pub fn values(
        &self,
        xs: &[u64],
    ) -> Result<Vec<Option<Result<SweepValue, SolverError>>>, SolverError> {
        let mut points = Vec::with_capacity(xs.len());
        let mut demands = Vec::with_capacity(xs.len());
        let mut good = Vec::with_capacity(xs.len());
        for &x in xs {
            let point = SweepPoint::new(&self.family, self.prime, &[(&self.variable, x)])?;
            let demand = (self.demands)(&point)?;
            good.push(demand.is_some());
            if let Some(demand) = demand {
                if demand.len() != self.sums {
                    return Err(SolverError::InvalidInput(format!(
                        "{} demands, expected {}",
                        demand.len(),
                        self.sums
                    )));
                }
                points.push(point);
                demands.push(demand);
            }
        }
        let mut values = value_points(
            &self.family,
            &points,
            &demands,
            &self.basis,
            &self.options,
            &self.relations,
        )?
        .into_iter();
        Ok(good
            .into_iter()
            .map(|good| if good { values.next() } else { None })
            .collect())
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
            series: self.series.clone(),
        })
    }
}

impl PrimeBlackBox for SweepFunctionAtPrime {
    /// The points of one bunch run side by side.
    fn probe(&self, xs: &[u64]) -> Vec<ProbeResult> {
        let started = std::time::Instant::now();
        let keep = |error: &SolverError| {
            self.error
                .lock()
                .expect("error")
                .get_or_insert(format!("prime {}, {xs:?}: {error}", self.prime));
        };
        let values = match self.values(xs) {
            Ok(values) => values,
            Err(error) => {
                keep(&error);
                return vec![Err(ProbeFailure("error")); xs.len()];
            }
        };
        let seconds = started.elapsed().as_secs_f64() / xs.len().max(1) as f64;
        xs.iter()
            .zip(values)
            .map(|(&x, value)| match value {
                None => Err(ProbeFailure("pole")),
                Some(Ok(value)) => {
                    if let Some(hook) = &self.hook {
                        hook(self.prime, x, &value, seconds);
                    }
                    Ok(value.expressed.coefficients.concat())
                }
                Some(Err(SolverError::Certification(message))) if message.starts_with(REFUSED) => {
                    Err(ProbeFailure("replay refused"))
                }
                Some(Err(error)) => {
                    keep(&error);
                    Err(ProbeFailure("error"))
                }
            })
            .collect()
    }
}
