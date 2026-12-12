//! Exact reductions: from weighted integrals with coefficients rational in the
//! dimension to independent terminals with exact coefficients.
//!
//! [`reduce_exact`] does it in one call. For batch systems the same work comes
//! in pieces, which are files: [`plan_exact`] learns the sectors and chooses the
//! terminals, [`compute_points`] computes the values at a range of points of one
//! prime, [`finish_exact`] merges the point files and reconstructs, or names
//! the points that are missing (and records them in the directory, since the
//! reconstruction chooses its points as it goes). Every file carries the digest
//! of the plan.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use rand::{Rng, SeedableRng};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::algebra::reconstruct::{
    BlackBox, PrimeBlackBox, ProbeFailure, ProbeLog, ProbeResult, RationalFunction,
    ReconstructionError, UnivariateOptions, reconstruct_univariate,
};
use crate::algebra::{Coefficient, ExactAlgebraLimits};
use crate::family::{IntegralFamily, IntegralKey};

use super::super::SolverError;
use super::super::sector_box::coefficient_of;
use super::basis::{TerminalBasis, independent};
use super::boxes::{BoxRules, MAX_DOTTED, MAX_POWER, SectorBox};
use super::cache::{SweepCache, SweepCacheOptions, write_atomic};
use super::certificate::CertificateOptions;
use super::groups::{DotGroup, dot_groups};
use super::point::SweepPoint;
use super::points::{CertifiedPoints, PointStore, ProbeRecord, read_points};
use super::sweep::{
    Demand, MAX_MASTER_RANK, NullRows, SweepOptions, Terminals, sectors, sweep_points,
};
use super::threads::with_threads;
use super::value::{
    GroupRelations, RelationOptions, SweepFunction, group_relations, one, pieces, raised_relations,
    sweep_in_groups, value, with_nulls,
};

mod series;

pub use series::{ExactSeriesOptions, SeriesExactReport, SeriesFault, SeriesPrimeReport};

/// Version of the plans that are made; those of version 1 are read as well when they
/// were made with all relations among the terminals ([`COMPLETE_ROWS`]).
pub const EXACT_PLAN_VERSION: u32 = 2;

/// Plans of version 1 whose null rows have fewer relations per sector can have
/// dependent terminals.
const COMPLETE_ROWS: usize = 32;

/// One right-hand side: integrals with coefficients in the family's context.
pub type ExactSum = Vec<(IntegralKey, Coefficient)>;

/// The terminals of an exact reduction.
#[derive(Clone, Debug)]
pub enum TerminalChoice {
    /// An independent set that the driver finds: in every relation among the
    /// terminals the most complex one is eliminated ([`TerminalBasis::choose`]).
    Automatic,
    /// These terminals, in this order; a result that needs another one is an
    /// error.
    Fixed(Vec<IntegralKey>),
    /// An independent set without these terminals
    /// ([`TerminalBasis::choose_avoiding`]).
    Avoiding(Vec<IntegralKey>),
}

/// What to reduce.
#[derive(Clone)]
pub struct ExactRequest {
    pub family: Arc<IntegralFamily>,
    /// Lines of the top sector.
    pub top: Vec<usize>,
    /// Cut lines: integrals without one of them are dropped.
    pub cut: Vec<usize>,
    /// Right-hand sides, reduced in one sweep.
    pub sums: Vec<ExactSum>,
    pub terminals: TerminalChoice,
    /// Boxes of the sweep of the sums.
    pub rules: BoxRules,
    /// Boxes of the sweep of low degree that finds the relations among the
    /// terminals.
    pub relation_rules: BoxRules,
    /// Sets of terminals that are reduced again in larger boxes
    /// ([`RelationOptions::raised`]). The plan adds to every set the terminals of
    /// the others that its boxes hold, as far as they bring relations.
    pub raised: Vec<Vec<IntegralKey>>,
}

impl ExactRequest {
    /// No cut, automatic terminals, the measured box rules; the relation sweep
    /// has a margin of one dot in the top sector and in those with one line
    /// less, where integrals at the edge of the box stay otherwise.
    pub fn new(family: Arc<IntegralFamily>, top: Vec<usize>, sums: Vec<ExactSum>) -> Self {
        let lines = top.len();
        let mut relation_rules = BoxRules::measured().with_dot_margin(lines, 1);
        if lines > 1 {
            relation_rules = relation_rules.with_dot_margin(lines - 1, 1);
        }
        Self {
            family,
            top,
            cut: Vec::new(),
            sums,
            terminals: TerminalChoice::Automatic,
            rules: BoxRules::measured(),
            relation_rules,
            raised: Vec::new(),
        }
    }

    /// Digest (blake3, hexadecimal) of the family, the top sector, the cut and
    /// the sums (terms merged and sorted). The box rules, the choice of the
    /// terminals and the options do not enter.
    pub fn digest(&self) -> Result<String, SolverError> {
        let mut hasher = blake3::Hasher::new();
        let mut put = |text: &str| {
            hasher.update(&(text.len() as u64).to_le_bytes());
            hasher.update(text.as_bytes());
        };
        put("rustred.tangent-sweep-demand.v1");
        put(self.family.fingerprint());
        put(&format!("{:?} {:?}", sorted(&self.top), sorted(&self.cut)));
        for sum in self.merged()? {
            put("sum");
            for (powers, coefficient) in sum {
                put(&format!("{powers:?}"));
                put(&coefficient.numerator.to_string());
                put(&coefficient.denominator.to_string());
            }
        }
        Ok(hasher.finalize().to_hex().to_string())
    }

    /// The sums with the terms of one integral merged.
    fn merged(&self) -> Result<Vec<BTreeMap<Vec<i16>, Coefficient>>, SolverError> {
        let context = self.family.coefficient_context();
        let slots = self.family.denominator_count();
        self.sums
            .iter()
            .map(|sum| {
                let mut merged: BTreeMap<Vec<i16>, Coefficient> = BTreeMap::new();
                for (key, coefficient) in sum {
                    let powers = powers_of(key, slots)?;
                    if !context.contains(coefficient) {
                        return Err(SolverError::InvalidInput(
                            "a coefficient is not in the family's context".into(),
                        ));
                    }
                    let entry = merged.entry(powers).or_insert_with(|| context.zero());
                    *entry = context
                        .try_add(entry, coefficient, ExactAlgebraLimits::default())
                        .map_err(|error| SolverError::InvalidInput(error.to_string()))?;
                }
                merged.retain(|_, coefficient| !coefficient.is_zero());
                Ok(merged)
            })
            .collect()
    }

    fn raised(&self) -> Result<Vec<Vec<Vec<i16>>>, SolverError> {
        let slots = self.family.denominator_count();
        self.raised
            .iter()
            .map(|set| set.iter().map(|key| powers_of(key, slots)).collect())
            .collect()
    }

    /// The only parameter of the family.
    fn variable(&self) -> Result<String, SolverError> {
        let context = self.family.coefficient_context();
        match context.parameter_names() {
            [name] if context.parameter(name).as_ref() == Some(self.family.dimension()) => {
                Ok(name.clone())
            }
            names => Err(SolverError::InvalidInput(format!(
                "an exact reduction needs a family with the dimension as its only parameter, not {names:?}"
            ))),
        }
    }

    /// The dotted lines of the groups in which the sums are swept.
    fn groups(&self) -> Result<Vec<Vec<(usize, usize)>>, SolverError> {
        let merged = self.merged()?;
        Ok(
            dot_groups(merged.iter().flat_map(|sum| sum.keys()).map(Vec::as_slice))?
                .into_iter()
                .map(|group| group.dots)
                .collect(),
        )
    }
}

/// How to run an exact reduction.
#[derive(Clone)]
pub struct ExactOptions {
    /// Threads; 0 uses the caller's pool, 1 runs on the calling thread.
    pub workers: usize,
    /// Points that run side by side.
    pub batch: usize,
    /// Certificate of every value; must be `None` with a cut.
    pub certificate: Option<CertificateOptions>,
    /// Plan, structures, fields and points; resumed when they are of this
    /// request. Without it everything is made in a temporary directory.
    pub directory: Option<PathBuf>,
    /// The structures in another directory than `directory/structures`: a
    /// lasting one of the family, shared by its requests (the replay refuses a
    /// structure of another box).
    pub structures: Option<PathBuf>,
    /// The fields in another directory than `directory/fields` (they depend on
    /// the prime and are large: a caller that keeps the directory may put them
    /// where it removes them).
    pub fields: Option<PathBuf>,
    /// Further directories from which structures are read
    /// ([`SweepCacheOptions::more_structures`]).
    pub more_structures: Vec<PathBuf>,
    pub max_primes: usize,
    pub seed: u64,
    /// T6 batch 2 (opt-in): per prime one series sweep at a point `d0` instead of
    /// a value per point ([`ExactSeriesOptions`]); the plan and its files are those
    /// of the scalar reduction. `None` is the scalar reduction.
    pub series: Option<ExactSeriesOptions>,
}

impl Default for ExactOptions {
    fn default() -> Self {
        Self {
            workers: 0,
            batch: 8,
            certificate: Some(CertificateOptions::default()),
            directory: None,
            structures: None,
            fields: None,
            more_structures: Vec::new(),
            max_primes: 16,
            seed: 7,
            series: None,
        }
    }
}

/// What an exact reduction did.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ExactReport {
    /// Values computed or read, over all primes (points that cannot be used have
    /// none).
    pub values: usize,
    /// Values computed by this call.
    pub computed: usize,
    pub primes: Vec<u64>,
    pub verification_primes: Vec<u64>,
    pub max_numerator_degree: usize,
    pub max_denominator_degree: usize,
    /// Relations among the terminals that each value eliminates.
    pub relations: usize,
    /// Terminals of a value before the elimination.
    pub raw_terminals: usize,
    /// Values, computed or read, whose sweeps were certified: all of them when it
    /// is [`Self::values`]. The files of points carry the mark. A reduction with
    /// [`ExactOptions::series`] counts its series sweeps as certified when it has a
    /// certificate and all its scalar values (the check of every image at `d1` and the
    /// fresh-prime verification) are certified, else none of them.
    pub certified: usize,
    /// As [`PointReport::larger_boxes`], for the values computed by this call.
    #[serde(default)]
    pub larger_boxes: usize,
    /// Sector seconds of the values computed by this call.
    pub core_seconds: f64,
    pub wall_seconds: f64,
    /// What the series did, for a reduction with [`ExactOptions::series`]; its series
    /// sweeps are counted in [`Self::values`], and in [`Self::certified`] through the
    /// certified scalar values that check every image and the lifted functions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<SeriesExactReport>,
}

/// An exact reduction.
#[derive(Clone, Debug)]
pub struct ExactReduction {
    pub digest: String,
    /// Independent terminals.
    pub terminals: Vec<IntegralKey>,
    /// `[sum][terminal]`, in the family's context.
    pub coefficients: Vec<Vec<Coefficient>>,
    pub report: ExactReport,
}

/// What the pieces of an exact reduction share.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ExactPlan {
    version: u32,
    digest: String,
    request: String,
    top: Vec<usize>,
    cut: Vec<usize>,
    sums: usize,
    rules: BoxRules,
    relation_rules: BoxRules,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    raised: Vec<Vec<Vec<i16>>>,
    /// Terminals that the plan adds to the raised sets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    added: Vec<Vec<Vec<i16>>>,
    /// Null rows in the sweep of the demands, and in those of the raised sets.
    #[serde(default, skip_serializing_if = "is_zero")]
    main_nulls: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    raised_nulls: usize,
    /// Lines that are dotted in the boxes of the demands
    /// ([`SweepOptions::box_dots`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    box_dots: Vec<(usize, usize)>,
    /// Points of the certificate of the plan's own sweeps.
    #[serde(default, skip_serializing_if = "is_zero")]
    certificate_points: usize,
    terminals: Vec<Vec<i16>>,
    /// Terminals that the relation sweep reduces again.
    again: Vec<Vec<i16>>,
    nulls: NullRows,
    raw_terminals: usize,
    relations: usize,
    primes: Vec<u64>,
    seed: u64,
    /// Seconds of the plan's own sweeps, learning included.
    seconds: f64,
    /// The terminals as keys.
    #[serde(skip)]
    keys: Vec<IntegralKey>,
}

/// The digest of a plan, with the fields that a later version adds: of all but the
/// digest and the seconds, with the names in order.
fn digest_of(plan: &serde_json::Value) -> String {
    fn write(value: &serde_json::Value, out: &mut String) {
        match value {
            serde_json::Value::Object(map) => {
                let sorted: BTreeMap<&String, &serde_json::Value> = map.iter().collect();
                out.push('{');
                for (name, value) in sorted {
                    out.push_str(&serde_json::Value::from(name.as_str()).to_string());
                    out.push(':');
                    write(value, out);
                    out.push(',');
                }
                out.push('}');
            }
            serde_json::Value::Array(list) => {
                out.push('[');
                for value in list {
                    write(value, out);
                    out.push(',');
                }
                out.push(']');
            }
            value => out.push_str(&value.to_string()),
        }
    }
    let mut plan = plan.clone();
    if let Some(map) = plan.as_object_mut() {
        map.remove("digest");
        map.remove("seconds");
    }
    let mut text = String::new();
    write(&plan, &mut text);
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

fn is_zero(number: &usize) -> bool {
    *number == 0
}

impl ExactPlan {
    /// The plan of a directory, if there is one. A plan of version 1 whose terminals
    /// can be dependent is an error; [`plan_exact`] makes another one in its place.
    pub fn read(directory: &Path) -> Result<Option<Self>, SolverError> {
        let plan = Self::read_any(directory)?;
        if plan.as_ref().is_some_and(Self::is_outdated) {
            return Err(input(format!(
                "{}: an earlier version made this plan, and its terminals can be dependent: plan again",
                directory.join(PLAN_FILE).display()
            )));
        }
        Ok(plan)
    }

    fn is_outdated(&self) -> bool {
        self.version == 1 && self.nulls.rows < COMPLETE_ROWS
    }

    fn read_any(directory: &Path) -> Result<Option<Self>, SolverError> {
        let path = directory.join(PLAN_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(input(format!("{}: {error}", path.display()))),
        };
        let bad = |error: &dyn std::fmt::Display| input(format!("{}: {error}", path.display()));
        let raw: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| bad(&e))?;
        let mut plan: Self = serde_json::from_value(raw.clone()).map_err(|e| bad(&e))?;
        let digest = match plan.version {
            1 => plan.digest_1()?,
            EXACT_PLAN_VERSION => digest_of(&raw),
            version => return Err(bad(&format!("a plan of version {version}"))),
        };
        if plan.digest != digest {
            return Err(bad(&"a changed plan"));
        }
        plan.keys = plan
            .terminals
            .iter()
            .map(|powers| key_of(powers))
            .collect::<Result<_, _>>()?;
        Ok(Some(plan))
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// The digest of the request it was made for.
    pub fn request_digest(&self) -> &str {
        &self.request
    }

    /// The independent terminals.
    pub fn terminals(&self) -> &[IntegralKey] {
        &self.keys
    }

    /// The primes of the reconstruction, in order.
    pub fn primes(&self) -> &[u64] {
        &self.primes
    }

    fn own_digest(&self) -> Result<String, SolverError> {
        serde_json::to_value(self)
            .map(|value| digest_of(&value))
            .map_err(|error| input(error.to_string()))
    }

    /// The digest of a plan of version 1: of its serialisation.
    fn digest_1(&self) -> Result<String, SolverError> {
        let bare = Self {
            digest: String::new(),
            seconds: 0.0,
            ..self.clone()
        };
        let text = serde_json::to_vec(&bare).map_err(|error| input(error.to_string()))?;
        Ok(blake3::hash(&text).to_hex().to_string())
    }

    fn outputs(&self) -> usize {
        self.sums * self.terminals.len()
    }

    /// The raised sets of a value.
    fn sets(&self) -> Vec<Vec<Vec<i16>>> {
        joined(&self.raised, &self.added)
    }

    /// Refuse a plan of another request.
    fn check(&self, request: &ExactRequest) -> Result<(), SolverError> {
        if self.request != request.digest()?
            || self.rules != request.rules
            || self.relation_rules != request.relation_rules
            || self.raised != request.raised()?
        {
            return Err(input(
                "the plan is of another request, or of other box rules or raised terminals".into(),
            ));
        }
        let slots = request.family.denominator_count();
        let powers = |terminals: &[IntegralKey]| -> Result<Vec<Vec<i16>>, SolverError> {
            terminals.iter().map(|key| powers_of(key, slots)).collect()
        };
        let other = match &request.terminals {
            TerminalChoice::Automatic => false,
            TerminalChoice::Fixed(terminals) => powers(terminals)? != self.terminals,
            TerminalChoice::Avoiding(terminals) => powers(terminals)?
                .iter()
                .any(|terminal| self.terminals.contains(terminal)),
        };
        if other {
            return Err(input("the plan is of other terminals: set the work directory's plan.json and points aside (or use another work directory) to plan for these terminals".into()));
        }
        Ok(())
    }
}

/// Points `first .. first + count` of the prime number `prime_index` of the
/// points that [`finish_exact`] asked for (recorded in the plan's directory).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointRange {
    pub prime_index: usize,
    pub first: usize,
    pub count: usize,
}

/// What [`compute_points`] did.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PointReport {
    pub prime: u64,
    /// Points of the range that were computed, and that the file had already.
    pub computed: usize,
    pub known: usize,
    /// Those of the range whose sweeps were certified.
    #[serde(default)]
    pub certified: usize,
    /// Points that are poles or that a replay refused.
    pub failed: usize,
    /// Sectors of a value that replayed a stored box whose learn started from a
    /// larger rank than the plan's demand needs (values do not learn; a plan learns
    /// the smaller box).
    #[serde(default)]
    pub larger_boxes: usize,
    pub core_seconds: f64,
    pub wall_seconds: f64,
}

/// The result of [`finish_exact`].
pub enum ExactOutcome {
    Done(Box<ExactReduction>),
    /// Points that are needed next.
    Missing(Vec<PointRange>),
}

/// A rough estimate ([`estimate_exact`]).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct ExactEstimate {
    pub sectors: usize,
    pub core_hours_per_value: f64,
    pub learn_core_hours: f64,
    /// Values over all primes.
    pub values: usize,
    pub core_hours: f64,
}

const PLAN_FILE: &str = "plan.json";

fn input(message: String) -> SolverError {
    SolverError::InvalidInput(message)
}

fn sorted(lines: &[usize]) -> Vec<usize> {
    let mut lines = lines.to_vec();
    lines.sort_unstable();
    lines
}

fn powers_of(key: &IntegralKey, slots: usize) -> Result<Vec<i16>, SolverError> {
    if key.powers().len() != slots {
        return Err(input(format!(
            "an integral has {} powers, the family {slots} denominators",
            key.powers().len()
        )));
    }
    key.powers()
        .iter()
        .map(|&power| {
            i16::try_from(power)
                .ok()
                .filter(|power| power.unsigned_abs() as usize <= MAX_POWER)
                .ok_or_else(|| input(format!("the power {power} is out of range")))
        })
        .collect()
}

fn key_of(powers: &[i16]) -> Result<IntegralKey, SolverError> {
    IntegralKey::try_new(powers.iter().map(|&power| i64::from(power)))
        .map_err(|error| input(error.to_string()))
}

/// The directory of a run: the caller's, or a temporary one.
struct Directory {
    path: PathBuf,
    temporary: bool,
}

impl Directory {
    fn new(options: &ExactOptions) -> Result<Self, SolverError> {
        let failed = |path: &Path, error| input(format!("{}: {error}", path.display()));
        if let Some(path) = &options.directory {
            std::fs::create_dir_all(path).map_err(|error| failed(path, error))?;
            return Ok(Self {
                path: path.clone(),
                temporary: false,
            });
        }
        // Process numbers are not unique in a directory that several hosts or
        // containers share: the name is random, and must be new.
        loop {
            let path = std::env::temp_dir().join(format!(
                "rustred-tangent-sweep-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self {
                        path,
                        temporary: true,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(failed(&path, error)),
            }
        }
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        if self.temporary {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

fn cache_options(directory: &Path, options: &ExactOptions) -> SweepCacheOptions {
    SweepCacheOptions {
        structures: Some(
            options
                .structures
                .clone()
                .unwrap_or_else(|| directory.join("structures")),
        ),
        more_structures: options.more_structures.clone(),
        fields: Some(
            options
                .fields
                .clone()
                .unwrap_or_else(|| directory.join("fields")),
        ),
        keep_fields: false,
    }
}

fn sweep_options(request: &ExactRequest, options: &ExactOptions, learn: bool) -> SweepOptions {
    SweepOptions {
        top: sorted(&request.top),
        min_lines: 1,
        rules: request.rules.clone(),
        cut: sorted(&request.cut),
        workers: options.workers,
        learn,
        certificate: options.certificate,
        replay_relations: 1_000,
        seed: options.seed,
        ..SweepOptions::default()
    }
}

fn relation_options(
    request: &ExactRequest,
    options: &ExactOptions,
    nulls: &NullRows,
    again: &[Vec<i16>],
    groups: &[Vec<(usize, usize)>],
    raised: &[Vec<Vec<i16>>],
    raised_nulls: usize,
) -> RelationOptions {
    RelationOptions {
        nulls: nulls.clone(),
        again: again.to_vec(),
        groups: groups.to_vec(),
        raised: raised.to_vec(),
        raised_nulls,
        rules: request.relation_rules.clone(),
        certificate: options.certificate,
    }
}

/// The sums at a point; `None` at a pole of a coefficient.
fn demands_at(
    sums: &[BTreeMap<Vec<i16>, Coefficient>],
    point: &SweepPoint,
) -> Result<Option<Vec<Demand>>, SolverError> {
    let mut demands = Vec::with_capacity(sums.len());
    for sum in sums {
        let mut demand = Demand::with_capacity(sum.len());
        for (powers, coefficient) in sum {
            // The only error is a vanishing denominator.
            let Ok(value) = point.evaluate(coefficient) else {
                return Ok(None);
            };
            demand.push((powers.clone(), point.arith().to_u64(value)));
        }
        demands.push(demand);
    }
    Ok(Some(demands))
}

/// Learn the sectors and choose the terminals.
///
/// The main sweep at one point gives the terminals; the relation sweep gives
/// the relations among them: null rows in every sector, and the terminals of the
/// sectors with the most lines reduced again in larger boxes. Terminals that
/// only the relation sweep has are eliminated with the help of those of their
/// sectors. The choice is checked at a second point of another prime.
pub fn plan_exact(
    request: &ExactRequest,
    options: &ExactOptions,
) -> Result<ExactPlan, SolverError> {
    let directory = Directory::new(options)?;
    plan_in(request, options, &directory.path)
}

fn plan_in(
    request: &ExactRequest,
    options: &ExactOptions,
    directory: &Path,
) -> Result<ExactPlan, SolverError> {
    if let Some(plan) = ExactPlan::read_any(directory)? {
        if !plan.is_outdated() {
            plan.check(request)?;
            return Ok(plan);
        }
        // The values of a plan that is made again are of other terminals: its point
        // files are set aside, where they are not read.
        let points = directory.join("points");
        if points.is_dir() {
            let aside = directory.join(format!("points-outdated-{}", plan.digest()));
            std::fs::rename(&points, &aside)
                .map_err(|error| input(format!("{}: {error}", points.display())))?;
        }
    }
    let started = Instant::now();
    let variable = request.variable()?;
    let sums = request.merged()?;
    if sums.is_empty() || sums.iter().any(BTreeMap::is_empty) {
        return Err(input("a sum without a term".into()));
    }
    let primes = plan_primes(options.max_primes);
    let mut random = rand::rngs::StdRng::seed_from_u64(options.seed ^ 0x7061_6c6e);
    let mut draw = |prime: u64| -> Result<(SweepPoint, Vec<Demand>), SolverError> {
        for _ in 0..16 {
            let x = random.random_range(1 << 20..prime);
            let point = SweepPoint::new(&request.family, prime, &[(&variable, x)])?;
            if let Some(demands) = demands_at(&sums, &point)? {
                return Ok((point, demands));
            }
        }
        Err(input(
            "the coefficients have a pole at every point tried".into(),
        ))
    };
    let (point, demands) = draw(primes[0])?;
    let cache = Arc::new(SweepCache::new(
        &request.family,
        cache_options(directory, options),
    )?);
    let learn = SweepOptions {
        cache: Some(cache.clone()),
        ..sweep_options(request, options, true)
    };
    let groups = request.groups()?;
    let sweep_main = |learn: &SweepOptions| {
        one(sweep_in_groups(
            &request.family,
            std::slice::from_ref(&point),
            std::slice::from_ref(&demands),
            learn,
        )?)
    };
    let mut learn = learn;
    let mut main = sweep_main(&learn)?;
    // Terminals of a high degree: boxes with a dotted line reduce what boxes of any
    // degree without one leave.
    let dotted = groups.iter().map(Vec::len).max().unwrap_or(0);
    while learn.box_dots.len() < MAX_BOX_DOTS && dotted + learn.box_dots.len() < MAX_DOTTED {
        let open: BTreeSet<&Vec<i16>> = main
            .terminals
            .iter()
            .flat_map(|sum| sum.keys())
            .filter(|terminal| rank_of(terminal) > MAX_MASTER_RANK)
            .collect();
        let Some(line) = closing_line(request, options, directory, &point, &learn, &open)? else {
            break;
        };
        learn.box_dots.push((line, 2));
        main = sweep_main(&learn)?;
    }
    let learn = learn;
    let raw: BTreeSet<&Vec<i16>> = main.terminals.iter().flat_map(|sum| sum.keys()).collect();
    let mut nulls = NullRows {
        count: 16,
        everywhere: true,
        ..NullRows::default()
    };
    let slots = request.family.denominator_count();
    let named = |terminals: &[IntegralKey]| -> Result<Vec<Vec<i16>>, SolverError> {
        terminals.iter().map(|key| powers_of(key, slots)).collect()
    };
    let wanted = match &request.terminals {
        TerminalChoice::Fixed(terminals) => Some(named(terminals)?),
        _ => None,
    };
    let avoid: BTreeSet<Vec<i16>> = match &request.terminals {
        TerminalChoice::Avoiding(terminals) => named(terminals)?.into_iter().collect(),
        _ => BTreeSet::new(),
    };
    let mut again = reduced_again(&raw, wanted.is_some());
    let raised = request.raised()?;
    let given: Vec<usize> = raised.iter().map(Vec::len).collect();
    // Sums of integrals that all vanish: nothing to choose.
    let empty = raw.is_empty() && wanted.is_none();
    let at = std::slice::from_ref(&point);
    let bare = NullRows::default();
    let sweep_sets = |sets: &[Vec<Vec<i16>>], count: usize| {
        let relations = relation_options(request, options, &bare, &[], &groups, sets, count);
        one(raised_relations(&request.family, at, &learn, &relations)?)
    };
    // Null rows of the boxes of the demands.
    let sweep_main_nulls = |count: usize| -> Result<Vec<Terminals>, SolverError> {
        let options = with_nulls(learn.clone(), count);
        let mut sweep = one(sweep_in_groups(
            &request.family,
            at,
            std::slice::from_ref(&demands),
            &options,
        )?)?;
        Ok(sweep.terminals.split_off(demands.len()))
    };
    let mut sets = raised.clone();
    let mut found = FoundRelations::default();
    if !empty {
        found.sets = sweep_sets(&sets, 0)?;
    }
    while add_terminals(&raised, &mut sets, &found.sets) {
        found.sets = sweep_sets(&sets, 0)?;
    }
    let (mut set_nulls, mut main_nulls) = (0, 0);
    let mut added: Vec<Vec<Vec<i16>>> = Vec::new();
    let mut useful: Vec<Vec<i16>> = Vec::new();
    let mut relations: Vec<Terminals> = Vec::new();
    let mut sums_there = main.terminals.clone();
    if !empty {
        let mut counts = (NULL_START, NULL_START);
        found.main_nulls = sweep_main_nulls(counts.1)?;
        if !raised.is_empty() {
            found.set_nulls = found.null_rows_of(sweep_sets(&sets, counts.0)?);
        }
        let needed = loop {
            if found.groups.is_empty() {
                let list: Vec<Vec<i16>> = again.iter().cloned().collect();
                let relations = relation_options(request, options, &nulls, &list, &groups, &[], 0);
                found.groups = one(group_relations(&request.family, at, &learn, &relations)?)?;
            }
            // Terminals that only the relations have (those of the raised sets
            // apart): the terminals of their sectors are reduced again as well.
            let outside: BTreeSet<Vec<bool>> = found
                .groups
                .iter()
                .flat_map(|group| &group.relations)
                .flat_map(|sum| sum.keys())
                .filter(|terminal| !raw.contains(terminal))
                .map(|terminal| support(terminal))
                .collect();
            let more: Vec<Vec<i16>> = raw
                .iter()
                .filter(|terminal| {
                    outside.contains(&support(terminal)) && !again.contains(**terminal)
                })
                .map(|terminal| (*terminal).clone())
                .collect();
            if !more.is_empty() {
                again.extend(more);
                found.groups.clear();
                continue;
            }
            if found
                .groups
                .iter()
                .any(|group| group.surplus(point.prime()) < NULL_SURPLUS)
            {
                nulls.count *= 2;
                found.groups.clear();
                continue;
            }
            let needed = found.needed(point.prime(), &given);
            if needed.set_surplus < NULL_SURPLUS {
                counts.0 *= 2;
                found.set_nulls = found.null_rows_of(sweep_sets(&sets, counts.0)?);
                continue;
            }
            if needed.main_surplus < NULL_SURPLUS {
                counts.1 *= 2;
                found.main_nulls = sweep_main_nulls(counts.1)?;
                continue;
            }
            break needed;
        };
        // A value needs the null rows that brought a relation, and a few that check
        // them.
        nulls.count = nulls.count.min(needed.nulls + NULL_CHECKS);
        let checked = |count: usize| if count == 0 { 0 } else { count + NULL_CHECKS };
        set_nulls = checked(needed.set_nulls);
        main_nulls = checked(needed.main_nulls);
        if needed.added.iter().any(|set| !set.is_empty()) {
            added = needed.added;
        }
        // Only the terminals with a reduction of their own are needed.
        useful = found
            .groups
            .iter()
            .flat_map(|group| group.again.iter().zip(&group.relations))
            .filter(|(_, relation)| !relation.is_empty())
            .map(|(terminal, _)| terminal.clone())
            .collect();
        relations = found.all();
        if set_nulls + main_nulls > 0 {
            // The boxes can be larger with null rows: the terminals of the values.
            let sets = joined(&raised, &added);
            let options_there = with_nulls(learn.clone(), main_nulls);
            let relations_there =
                relation_options(request, options, &nulls, &useful, &groups, &sets, set_nulls);
            let there = one(pieces(
                &request.family,
                at,
                std::slice::from_ref(&demands),
                &options_there,
                &relations_there,
            )?)?;
            (sums_there, relations) = (there.sweep.terminals, there.found);
        }
    }
    let basis = match (&wanted, empty) {
        (_, true) => TerminalBasis::new(Vec::new())?,
        (None, _) => {
            TerminalBasis::choose_avoiding(point.prime(), &sums_there, &relations, &avoid)?
        }
        (Some(terminals), _) => TerminalBasis::new(terminals.clone())?,
    };
    let expressed = basis.express(point.prime(), &sums_there, &relations)?;
    let mut plan = ExactPlan {
        version: EXACT_PLAN_VERSION,
        digest: String::new(),
        request: request.digest()?,
        top: sorted(&request.top),
        cut: sorted(&request.cut),
        sums: sums.len(),
        rules: request.rules.clone(),
        relation_rules: request.relation_rules.clone(),
        raised,
        added,
        main_nulls,
        raised_nulls: set_nulls,
        box_dots: learn.box_dots.clone(),
        certificate_points: options.certificate.map_or(0, |own| own.points),
        terminals: basis.terminals().to_vec(),
        again: useful,
        nulls,
        raw_terminals: raw.len(),
        relations: expressed.relations,
        primes,
        seed: options.seed,
        seconds: 0.0,
        keys: basis
            .terminals()
            .iter()
            .map(|powers| key_of(powers))
            .collect::<Result<_, _>>()?,
    };
    // A second point of another prime, replayed: the same terminals suffice.
    if empty {
        plan.digest = plan.own_digest()?;
        return Ok(plan);
    }
    let (second, demands) = draw(plan.primes[1])?;
    let check = value(
        &request.family,
        &second,
        &demands,
        &basis,
        &with_nulls(learn.clone(), plan.main_nulls),
        &relation_options(
            request,
            options,
            &plan.nulls,
            &plan.again,
            &groups,
            &plan.sets(),
            plan.raised_nulls,
        ),
    )?;
    if check.expressed.relations > plan.relations {
        return Err(SolverError::Certification(format!(
            "{} relations among the terminals at a second point, {} at the first one",
            check.expressed.relations, plan.relations
        )));
    }
    plan.seconds = started.elapsed().as_secs_f64();
    plan.digest = plan.own_digest()?;
    let text = serde_json::to_vec_pretty(&plan).map_err(|error| input(error.to_string()))?;
    write_atomic(&directory.join(PLAN_FILE), &text)?;
    Ok(plan)
}

/// Null rows without a new relation before the null rows are taken to have found
/// all relations of a group.
const NULL_SURPLUS: usize = 6;

/// Null rows of a value beyond those that find all relations.
const NULL_CHECKS: usize = 2;

/// Null rows of the boxes of the demands at first.
const NULL_START: usize = NULL_SURPLUS + NULL_CHECKS;

/// The given terminals of the raised sets and the added ones.
fn joined(given: &[Vec<Vec<i16>>], added: &[Vec<Vec<i16>>]) -> Vec<Vec<Vec<i16>>> {
    let mut sets = given.to_vec();
    for (set, added) in sets.iter_mut().zip(added) {
        set.extend(added.iter().cloned());
    }
    sets
}

/// Add to every set the terminals of the relations of all sets that the boxes of
/// its given members hold. (A corner without numerators is not reduced again.) The
/// sets leave different terminals of a sector, each those of its own dotted lines;
/// a terminal of one set in the box of another one relates them.
fn add_terminals(
    given: &[Vec<Vec<i16>>],
    sets: &mut [Vec<Vec<i16>>],
    found: &[GroupRelations],
) -> bool {
    let terminals: BTreeSet<&Vec<i16>> = found
        .iter()
        .flat_map(|set| &set.relations)
        .flat_map(|relation| relation.keys())
        .filter(|terminal| terminal.iter().any(|&power| !(0..=1).contains(&power)))
        .collect();
    let mut grown = false;
    for (set, given) in sets.iter_mut().zip(given) {
        let group = DotGroup::of(given);
        let own: BTreeSet<Vec<i16>> = set.iter().cloned().collect();
        let more = terminals
            .iter()
            .filter(|terminal| group.covers(terminal) && !own.contains(**terminal));
        set.extend(more.map(|terminal| (*terminal).clone()));
        grown |= set.len() > own.len();
    }
    grown
}

/// Dotted lines that a plan adds to the boxes of the demands at most.
const MAX_BOX_DOTS: usize = 2;

/// The degree of the numerator.
fn rank_of(powers: &[i16]) -> usize {
    powers.iter().map(|&power| (-power.min(0)) as usize).sum()
}

/// The line with whose dot the boxes leave the fewest of the open terminals, if one
/// leaves fewer: tried for every sector by itself, with the sector's lines cut.
fn closing_line(
    request: &ExactRequest,
    options: &ExactOptions,
    directory: &Path,
    point: &SweepPoint,
    learn: &SweepOptions,
    open: &BTreeSet<&Vec<i16>>,
) -> Result<Option<usize>, SolverError> {
    let mut sectors: BTreeMap<Vec<usize>, Vec<Demand>> = BTreeMap::new();
    for terminal in open {
        let lines = (0..terminal.len()).filter(|&slot| terminal[slot] > 0);
        sectors
            .entry(lines.collect())
            .or_default()
            .push(vec![((*terminal).clone(), 1)]);
    }
    let cache = Arc::new(SweepCache::new(
        &request.family,
        SweepCacheOptions {
            structures: None,
            ..cache_options(directory, options)
        },
    )?);
    let taken: BTreeSet<usize> = learn.box_dots.iter().map(|&(line, _)| line).collect();
    let trials: Vec<(usize, &Vec<usize>, &Vec<Demand>)> = sectors
        .iter()
        .flat_map(|(lines, demands)| {
            let free = lines.iter().filter(|&line| !taken.contains(line));
            free.map(move |&line| (line, lines, demands))
        })
        .collect();
    // What every trial leaves: integrals of a high degree, integrals.
    let left: Vec<(usize, &Vec<usize>, (usize, usize))> = with_threads(options.workers, || {
        trials
            .into_par_iter()
            .map(|(line, lines, demands)| {
                let mut box_dots = learn.box_dots.clone();
                box_dots.push((line, 2));
                let cut: BTreeSet<usize> = lines.iter().chain(&request.cut).copied().collect();
                let trial = SweepOptions {
                    top: lines.clone(),
                    min_lines: lines.len(),
                    cut: cut.into_iter().collect(),
                    box_dots,
                    workers: 0,
                    cache: Some(cache.clone()),
                    certificate: None,
                    ..learn.clone()
                };
                let result = one(sweep_points(
                    &request.family,
                    std::slice::from_ref(point),
                    std::slice::from_ref(demands),
                    &trial,
                )?)?;
                let there: BTreeSet<&Vec<i16>> =
                    result.terminals.iter().flat_map(|sum| sum.keys()).collect();
                let high = there.iter().filter(|t| rank_of(t) > MAX_MASTER_RANK);
                Ok((line, lines, (high.count(), there.len())))
            })
            .collect::<Result<_, SolverError>>()
    })?;
    // A sector without the line stays as it is.
    let mut scores: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    for &(line, lines, (high, all)) in &left {
        let score = scores.entry(line).or_insert((open.len(), open.len()));
        score.0 = score.0 - sectors[lines].len() + high;
        score.1 = score.1 - sectors[lines].len() + all;
    }
    Ok(scores
        .into_iter()
        .filter(|(_, (high, _))| *high < open.len())
        .min_by_key(|&(line, score)| (score, line))
        .map(|(line, _)| line))
}

/// The terminals that are reduced again, in boxes of at least the degree of one seed:
/// a terminal at the edge of its box can be one of a larger box. All that have a dot or
/// a numerator (a sector that receives a low degree has a small box at any number of
/// lines), and those of the sectors with the most lines; when the terminals are
/// given, only the latter: a relation among the given ones is an error.
fn reduced_again(raw: &BTreeSet<&Vec<i16>>, given: bool) -> BTreeSet<Vec<i16>> {
    let lines = |terminal: &[i16]| terminal.iter().filter(|&&power| power > 0).count();
    let corner = |terminal: &[i16]| terminal.iter().all(|power| (0..=1).contains(power));
    let most = raw.iter().map(|terminal| lines(terminal)).max();
    raw.iter()
        .filter(|terminal| {
            most.is_some_and(|most| lines(terminal) + 1 >= most) || (!given && !corner(terminal))
        })
        .map(|terminal| (*terminal).clone())
        .collect()
}

/// The relations among the terminals that a plan finds at its first point.
#[derive(Default)]
struct FoundRelations {
    /// Of the relation sweeps of the groups of dotted lines.
    groups: Vec<GroupRelations>,
    /// Of the terminals of the raised sets, and of their null rows.
    sets: Vec<GroupRelations>,
    set_nulls: Vec<Vec<Terminals>>,
    /// Of the null rows in the boxes of the demands.
    main_nulls: Vec<Terminals>,
}

/// What a value needs of them.
struct NeededRelations {
    /// Per raised set: of the terminals beyond the given ones, those that brought a
    /// relation.
    added: Vec<Vec<Vec<i16>>>,
    /// The null rows up to the last one that brought a relation: of the groups, the
    /// sets, the demands.
    nulls: usize,
    set_nulls: usize,
    main_nulls: usize,
    /// Null rows that brought nothing new, of the sets (the fewest of one) and of
    /// the demands.
    set_surplus: usize,
    main_surplus: usize,
}

impl FoundRelations {
    /// The null rows of sweeps of the raised sets.
    fn null_rows_of(&self, sets: Vec<GroupRelations>) -> Vec<Vec<Terminals>> {
        sets.into_iter()
            .map(|mut set| set.relations.split_off(set.again.len()))
            .collect()
    }

    fn all(&self) -> Vec<Terminals> {
        self.groups
            .iter()
            .chain(&self.sets)
            .flat_map(|group| &group.relations)
            .chain(self.set_nulls.iter().flatten())
            .chain(&self.main_nulls)
            .cloned()
            .collect()
    }

    /// In this order: the given terminals of the sets, the terminals that the
    /// groups reduce again, the other terminals of the sets, the null rows of the
    /// groups, the sets and the demands.
    fn needed(&self, prime: u64, given: &[usize]) -> NeededRelations {
        let mut all: Vec<Terminals> = Vec::new();
        for (set, &given) in self.sets.iter().zip(given) {
            all.extend_from_slice(&set.relations[..given]);
        }
        for group in &self.groups {
            all.extend_from_slice(&group.relations[..group.again.len()]);
        }
        let known = all.len();
        for (set, &given) in self.sets.iter().zip(given) {
            all.extend_from_slice(&set.relations[given..]);
        }
        for group in &self.groups {
            all.extend_from_slice(&group.relations[group.again.len()..]);
        }
        for rows in self.set_nulls.iter().chain([&self.main_nulls]) {
            all.extend_from_slice(rows);
        }
        let new = independent(prime, &all);
        let mut new = new[known..].iter().copied();
        let added = self
            .sets
            .iter()
            .zip(given)
            .map(|(set, &given)| {
                let mut kept = set.again[given..].to_vec();
                kept.retain(|_| new.next() == Some(true));
                kept
            })
            .collect();
        // Rows up to the last new one, and those that are not new.
        let mut rows = |count: usize| -> (usize, usize) {
            let own: Vec<bool> = new.by_ref().take(count).collect();
            let last = own.iter().rposition(|&new| new);
            (
                last.map_or(0, |last| last + 1),
                own.iter().filter(|&&new| !new).count(),
            )
        };
        let mut nulls = 0;
        for group in &self.groups {
            nulls = nulls.max(rows(group.relations.len() - group.again.len()).0);
        }
        let (mut set_nulls, mut set_surplus) = (0, usize::MAX);
        for set in &self.set_nulls {
            let (count, surplus) = rows(set.len());
            set_nulls = set_nulls.max(count);
            set_surplus = set_surplus.min(surplus);
        }
        let (main_nulls, main_surplus) = rows(self.main_nulls.len());
        NeededRelations {
            added,
            nulls,
            set_nulls,
            main_nulls,
            set_surplus,
            main_surplus,
        }
    }
}

fn support(terminal: &[i16]) -> Vec<bool> {
    terminal.iter().map(|&power| power > 0).collect()
}

/// Primes below `2^61`, descending: the sums of the products of the sweeps need
/// the fewest reductions there.
fn plan_primes(max_primes: usize) -> Vec<u64> {
    let mut primes = Vec::new();
    let mut candidate = (1u64 << 61) - 1;
    while primes.len() < max_primes + 8 {
        if symbolica::domains::integer::Integer::from(candidate).is_prime(0) {
            primes.push(candidate);
        }
        candidate -= 2;
    }
    primes
}

/// The black box of a plan.
fn function(
    request: &ExactRequest,
    plan: &ExactPlan,
    options: &ExactOptions,
    directory: &Path,
    tally: &Arc<Tally>,
) -> Result<SweepFunction, SolverError> {
    // The values of a plan draw their null rows with the plan's own seed, whatever the
    // options say now: all values of a plan are made in the same way.
    let options = &ExactOptions {
        seed: plan.seed,
        ..options.clone()
    };
    let sums = request.merged()?;
    let tally = tally.clone();
    let certified = options.certificate.is_some();
    Ok(SweepFunction::new(
        request.family.clone(),
        &request.variable()?,
        Arc::new(move |point: &SweepPoint| demands_at(&sums, point)),
        plan.sums,
        TerminalBasis::new(plan.terminals.clone())?,
        with_nulls(
            SweepOptions {
                box_dots: plan.box_dots.clone(),
                ..sweep_options(request, options, false)
            },
            plan.main_nulls,
        ),
        relation_options(
            request,
            options,
            &plan.nulls,
            &plan.again,
            &request.groups()?,
            &plan.sets(),
            plan.raised_nulls,
        ),
        cache_options(directory, options),
    )?
    .with_hook(Arc::new(move |prime, x, value, _| {
        tally.add(
            (prime, x),
            value.sweep.processor_seconds + value.relations.processor_seconds,
            certified && value.sweep.telescoped,
        );
        let sectors = value.sweep.sectors.iter().chain(&value.relations.sectors);
        let larger = sectors.filter(|sector| sector.larger).count();
        tally.larger.fetch_max(larger, Ordering::Relaxed);
    })))
}

/// Values and seconds of this call.
#[derive(Default)]
struct Tally {
    values: AtomicU64,
    certified: AtomicU64,
    milliseconds: AtomicU64,
    /// The points of the certified values.
    points: CertifiedPoints,
    /// Sectors of a value that replayed a box learned for a larger demand (the
    /// largest number over the values).
    larger: AtomicUsize,
}

impl Tally {
    fn add(&self, point: (u64, u64), seconds: f64, certified: bool) {
        self.values.fetch_add(1, Ordering::Relaxed);
        self.certified
            .fetch_add(u64::from(certified), Ordering::Relaxed);
        if certified {
            self.points.lock().expect("certified").insert(point);
        }
        self.milliseconds
            .fetch_add((seconds * 1e3) as u64, Ordering::Relaxed);
    }

    fn seconds(&self) -> f64 {
        self.milliseconds.load(Ordering::Relaxed) as f64 / 1e3
    }
}

/// Plan, values, reconstruction and verification in one call.
pub fn reduce_exact(
    request: &ExactRequest,
    options: &ExactOptions,
) -> Result<ExactReduction, SolverError> {
    if let Some(series) = &options.series {
        return series::reduce_exact_series(request, options, series);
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
    let function = function(request, &plan, options, &directory.path, &tally)?;
    let points = directory.path.join("points");
    std::fs::create_dir_all(&points)
        .map_err(|error| input(format!("{}: {error}", points.display())))?;
    let mut store = PointStore::new(
        plan.digest(),
        plan.outputs(),
        Some(points.join("exact.points")),
        tally.points.clone(),
    );
    for file in point_files(&points)? {
        store.merge(read_points(&file, plan.digest(), plan.outputs())?)?;
    }
    let known = store.counts();
    let found = on_this_thread(options, || {
        reconstruct_univariate(
            &function,
            &function,
            &univariate(&plan, options),
            Some(&mut store),
        )
    })?;
    if let Some(error) = function.error() {
        return Err(SolverError::Certification(format!(
            "a value failed: {error}"
        )));
    }
    let found = found.map_err(reconstruction_error)?;
    reduction(request, &plan, found, &tally, known, started)
}

/// Run the reconstruction on the calling thread. The computer algebra of the
/// family's coefficients is entered from that thread alone; the sweeps, modular
/// arithmetic, have the threads of the options. (With 0 threads all of it runs
/// in the caller's pool.)
fn on_this_thread<T: Send>(
    options: &ExactOptions,
    work: impl FnOnce() -> T + Send,
) -> Result<T, SolverError> {
    with_threads(options.workers.min(1), || Ok(work()))
}

/// Options of the reconstruction: one group of functions per sum; the plan's
/// primes are those of the fresh verification.
fn univariate(plan: &ExactPlan, options: &ExactOptions) -> UnivariateOptions {
    let terminals = plan.terminals.len().max(1);
    UnivariateOptions {
        bunch: options.batch.max(1),
        parallel_bunches: 1,
        max_primes: options.max_primes,
        verify_points: 1,
        primes: Some(plan.primes.clone()),
        groups: Some(
            (0..plan.outputs())
                .map(|output| output / terminals)
                .collect(),
        ),
        carry_denominators: true,
        split_denominators: true,
        ..UnivariateOptions::default()
    }
}

fn reconstruction_error(error: ReconstructionError) -> SolverError {
    match error {
        ReconstructionError::InvalidOptions(message) => input(message),
        ReconstructionError::Resources(error) => SolverError::Resources(error),
        error => SolverError::Certification(error.to_string()),
    }
}

fn reduction(
    request: &ExactRequest,
    plan: &ExactPlan,
    found: crate::algebra::reconstruct::Reconstruction,
    tally: &Tally,
    known: (usize, usize),
    started: Instant,
) -> Result<ExactReduction, SolverError> {
    let context = request.family.coefficient_context();
    let coefficients: Vec<Vec<Coefficient>> = found
        .functions
        .chunks(plan.terminals.len().max(1))
        .map(|row| {
            row.iter()
                .map(|function: &RationalFunction| coefficient_of(function, context, 0))
                .collect()
        })
        .collect();
    let report = &found.report;
    let computed = tally.values.load(Ordering::Relaxed) as usize;
    Ok(ExactReduction {
        digest: plan.request.clone(),
        terminals: plan.keys.clone(),
        coefficients,
        report: ExactReport {
            values: known.0 + computed,
            computed,
            primes: report.primes.iter().map(|prime| prime.prime).collect(),
            verification_primes: report.verifications.iter().map(|v| v.prime).collect(),
            max_numerator_degree: report.max_numerator_degree,
            max_denominator_degree: report.max_denominator_degree,
            relations: plan.relations,
            raw_terminals: plan.raw_terminals,
            certified: known.1 + tally.certified.load(Ordering::Relaxed) as usize,
            larger_boxes: tally.larger.load(Ordering::Relaxed),
            core_seconds: tally.seconds(),
            wall_seconds: started.elapsed().as_secs_f64(),
            series: None,
        },
    })
}

/// The point files of a directory.
fn point_files(directory: &Path) -> Result<Vec<PathBuf>, SolverError> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(directory)
        .map_err(|error| input(format!("{}: {error}", directory.display())))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "points")
        })
        .collect();
    files.sort();
    Ok(files)
}

/// Compute the values at a range of points and append them to `file`. A range
/// that was interrupted goes on where it stopped.
pub fn compute_points(
    request: &ExactRequest,
    plan: &ExactPlan,
    options: &ExactOptions,
    range: PointRange,
    file: &Path,
) -> Result<PointReport, SolverError> {
    plan.check(request)?;
    let directory = options
        .directory
        .clone()
        .ok_or_else(|| input("the points of a plan need its directory".into()))?;
    let (prime, points) = Wanted::read(&directory, plan)?.range(range)?;
    let started = Instant::now();
    let tally = Arc::new(Tally::default());
    let function = function(request, plan, options, &directory, &tally)?;
    let mut store = PointStore::new(
        plan.digest(),
        plan.outputs(),
        Some(file.to_path_buf()),
        tally.points.clone(),
    );
    if file.exists() {
        store.merge(read_points(file, plan.digest(), plan.outputs())?)?;
    }
    let missing: Vec<u64> = points
        .iter()
        .copied()
        .filter(|&x| !store.has(prime, x))
        .collect();
    let mut report = PointReport {
        prime,
        known: points.len() - missing.len(),
        ..PointReport::default()
    };
    if missing.is_empty() {
        report.certified = store.certified(prime, &points);
        return Ok(report);
    }
    let at = function.at_prime(prime);
    let at = match (at, function.error()) {
        (_, Some(error)) => return Err(SolverError::Certification(error)),
        (None, None) => return Err(input(format!("the prime {prime} cannot be used"))),
        (Some(at), None) => at,
    };
    for chunk in missing.chunks(options.batch.max(1)) {
        let results = at.probe(chunk);
        if let Some(error) = function.error() {
            return Err(SolverError::Certification(format!(
                "a value failed: {error}"
            )));
        }
        let records: Vec<ProbeRecord> = chunk
            .iter()
            .copied()
            .zip(results.into_iter().map(Result::ok))
            .collect();
        report.computed += records.len();
        report.failed += records
            .iter()
            .filter(|(_, values)| values.is_none())
            .count();
        store
            .record(prime, &records)
            .map_err(|error| input(format!("{}: {error}", file.display())))?;
    }
    report.certified = store.certified(prime, &points);
    report.larger_boxes = tally.larger.load(Ordering::Relaxed);
    report.core_seconds = tally.seconds();
    report.wall_seconds = started.elapsed().as_secs_f64();
    Ok(report)
}

/// The points that [`finish_exact`] asked for, per prime in the order of the
/// first ask, each prime's points in the order asked. A file of the plan's
/// directory, only ever extended, so that a [`PointRange`] keeps its points.
const WANTED_FILE: &str = "wanted.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Wanted {
    plan: String,
    primes: Vec<WantedPrime>,
}

#[derive(Debug, Serialize, Deserialize)]
struct WantedPrime {
    prime: u64,
    points: Vec<u64>,
}

impl Wanted {
    /// The points of the plan's directory; none before the first ask.
    fn read(directory: &Path, plan: &ExactPlan) -> Result<Self, SolverError> {
        let path = directory.join(WANTED_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    plan: plan.digest.clone(),
                    primes: Vec::new(),
                });
            }
            Err(error) => return Err(input(format!("{}: {error}", path.display()))),
        };
        let wanted: Self = serde_json::from_slice(&bytes)
            .map_err(|error| input(format!("{}: {error}", path.display())))?;
        if wanted.plan != plan.digest {
            return Err(input(format!(
                "{}: the points of another plan",
                path.display()
            )));
        }
        Ok(wanted)
    }

    fn write(&self, directory: &Path) -> Result<(), SolverError> {
        let bytes = serde_json::to_vec(self).map_err(|error| input(error.to_string()))?;
        write_atomic(&directory.join(WANTED_FILE), &bytes)
    }

    /// Add the points that a reconstruction asked for.
    fn add(&mut self, asked: &[(u64, Vec<u64>)]) {
        for (prime, points) in asked {
            let index = match self.primes.iter().position(|p| p.prime == *prime) {
                Some(index) => index,
                None => {
                    self.primes.push(WantedPrime {
                        prime: *prime,
                        points: Vec::new(),
                    });
                    self.primes.len() - 1
                }
            };
            let entry = &mut self.primes[index];
            let mut known: BTreeSet<u64> = entry.points.iter().copied().collect();
            entry
                .points
                .extend(points.iter().copied().filter(|&x| known.insert(x)));
        }
    }

    /// The prime and the points of a range.
    fn range(&self, range: PointRange) -> Result<(u64, Vec<u64>), SolverError> {
        let prime = self.primes.get(range.prime_index).ok_or_else(|| {
            input(format!(
                "the finish asked for points at {} primes, not at prime {}",
                self.primes.len(),
                range.prime_index
            ))
        })?;
        let points = range
            .first
            .checked_add(range.count)
            .and_then(|end| prime.points.get(range.first..end))
            .ok_or_else(|| {
                input(format!(
                    "the finish asked for {} points at prime {}, not for {} from {}",
                    prime.points.len(),
                    range.prime_index,
                    range.count,
                    range.first
                ))
            })?;
        Ok((prime.prime, points.to_vec()))
    }

    /// The ranges of the points that `store` does not have.
    fn missing(&self, store: &PointStore) -> Vec<PointRange> {
        let mut ranges = Vec::new();
        for (prime_index, prime) in self.primes.iter().enumerate() {
            let mut open: Option<PointRange> = None;
            for (position, &x) in prime.points.iter().enumerate() {
                if store.has(prime.prime, x) {
                    ranges.extend(open.take());
                } else {
                    open.get_or_insert(PointRange {
                        prime_index,
                        first: position,
                        count: 0,
                    })
                    .count += 1;
                }
            }
            ranges.extend(open);
        }
        ranges
    }
}

/// A black box that has no values of its own: every point that no file has is
/// absent, and the reconstruction stops with the points it asked for.
struct Absent {
    outputs: usize,
}

struct AbsentAtPrime;

impl BlackBox for &Absent {
    type Prime = AbsentAtPrime;

    fn outputs(&self) -> usize {
        self.outputs
    }

    fn at_prime(&self, _: u64) -> Option<AbsentAtPrime> {
        Some(AbsentAtPrime)
    }
}

impl PrimeBlackBox for AbsentAtPrime {
    fn probe(&self, xs: &[u64]) -> Vec<ProbeResult> {
        vec![Err(ProbeFailure::ABSENT); xs.len()]
    }
}

/// Merge point files (in any order; a point that several files have must have
/// the same values) with the directory's own ones and reconstruct. The value
/// of the verification at a fresh prime is computed here.
pub fn finish_exact(
    request: &ExactRequest,
    plan: &ExactPlan,
    options: &ExactOptions,
    files: &[PathBuf],
) -> Result<ExactOutcome, SolverError> {
    plan.check(request)?;
    let directory = options
        .directory
        .clone()
        .ok_or_else(|| input("the points of a plan need its directory".into()))?;
    let started = Instant::now();
    let tally = Arc::new(Tally::default());
    let mut store = PointStore::new(plan.digest(), plan.outputs(), None, tally.points.clone());
    let own = directory.join("points");
    let mut all: Vec<PathBuf> = files.to_vec();
    if own.is_dir() {
        all.extend(point_files(&own)?);
    }
    for file in &all {
        store.merge(read_points(file, plan.digest(), plan.outputs())?)?;
    }
    let known = store.counts();
    let verifier = function(request, plan, options, &directory, &tally)?;
    let absent = Absent {
        outputs: plan.outputs(),
    };
    // The reconstruction reads up to `FINISH_AHEAD` points ahead where it
    // does not know how many it needs (the first prime), so a round asks for
    // many points at once.
    let univariate = UnivariateOptions {
        bunch: FINISH_AHEAD,
        max_points_per_prime: MAX_POINTS,
        ..univariate(plan, options)
    };
    let found = on_this_thread(options, || {
        reconstruct_univariate(&&absent, &verifier, &univariate, Some(&mut store))
    })?;
    if let Some(error) = verifier.error() {
        return Err(SolverError::Certification(format!(
            "a value failed: {error}"
        )));
    }
    match found {
        Ok(found) => reduction(request, plan, found, &tally, known, started)
            .map(|reduction| ExactOutcome::Done(Box::new(reduction))),
        Err(ReconstructionError::Absent { wanted: asked }) => {
            let mut wanted = Wanted::read(&directory, plan)?;
            wanted.add(&asked);
            wanted.write(&directory)?;
            let missing = wanted.missing(&store);
            if missing.is_empty() {
                return Err(SolverError::Certification(
                    "the reconstruction asked for points that the files have".into(),
                ));
            }
            Ok(ExactOutcome::Missing(missing))
        }
        Err(error) => Err(reconstruction_error(error)),
    }
}

/// Most points of one prime.
const MAX_POINTS: usize = 4096;

/// Points that a finish reads ahead of those that it needs.
const FINISH_AHEAD: usize = 64;

/// A rough estimate, from the boxes of the sectors alone.
///
/// The seconds per integral of a box, per sector and per field, and the growth of
/// the degrees with the demand, are fits to reductions of three to five loops on
/// one busy host: 18 requests between 12 and 2,300 processor seconds are met
/// within a factor of 2.5 in both directions. Other hosts and loads come on top.
pub fn estimate_exact(request: &ExactRequest) -> Result<ExactEstimate, SolverError> {
    let cache = SweepCache::new(&request.family, SweepCacheOptions::default())?;
    let options = sweep_options(request, &ExactOptions::default(), false);
    let slots = request.family.denominator_count();
    let merged = request.merged()?;
    let mut rank = 0usize;
    let mut dots = 0usize;
    for powers in merged.iter().flat_map(|sum| sum.keys()) {
        let degree: i32 = powers.iter().map(|&p| i32::from(-p.min(0))).sum();
        let here: i32 = powers.iter().map(|&p| i32::from(p.max(1) - 1)).sum();
        rank = rank.max(degree as usize);
        dots = dots.max(here as usize);
    }
    let groups = request.groups()?;
    let top = request.top.len();
    // The degree that arrives in the sectors with a number of lines: a pinched
    // line lowers it as soon as the boxes above have no margin.
    let mut arrives = vec![rank; top + 1];
    for lines in (0..top).rev() {
        let margin = request.rules.rank_margin(lines + 1);
        arrives[lines] = arrives[lines + 1].min((arrives[lines + 1] + margin).saturating_sub(1));
    }
    let mut estimate = ExactEstimate::default();
    // Seconds per value that grow with the boxes.
    let mut boxes = 0.0;
    let mut lowest = top;
    for mask in sectors(&options, &cache)? {
        let lines: Vec<usize> = (0..slots).filter(|slot| mask >> slot & 1 == 1).collect();
        lowest = lowest.min(lines.len());
        let degree = (arrives[lines.len()] + request.rules.rank_margin(lines.len())).min(MAX_POWER);
        let mut columns = 0.0;
        for dots in &groups {
            let own: Vec<(usize, usize)> = dots
                .iter()
                .copied()
                .filter(|(line, _)| lines.contains(line))
                .collect();
            let bx = SectorBox::new(slots, &lines, &own, degree, None)?;
            columns += bx.state_count() as f64 * monomials(slots - lines.len(), degree);
        }
        // Microseconds per integral, at 14 .. 6 lines.
        let cost = match lines.len() {
            13.. => 130.0,
            12 => 70.0,
            11 => 45.0,
            _ => 22.0,
        };
        boxes += columns * cost * 1e-6;
        estimate.sectors += 1;
    }
    let sectors = estimate.sectors as f64;
    let beyond = slots as f64 - 9.0;
    // Seconds per sector and value whatever the box (fields read and rows made
    // for a bunch of points, the relation sweep), and seconds per sector and
    // prime for the generation of the fields.
    let fixed = 0.0053 * 1.5f64.powf(beyond);
    let generation = 0.02 * 1.62f64.powf(beyond);
    // The degree of the coefficients in the dimension: it grows with the levels
    // below the top and with the degree and dots of the integrals.
    let depth = (top - lowest) as f64;
    let size = (rank + dots) as f64;
    let degree = 5.0 + 0.06 * 1.2f64.powf(slots as f64 - 14.0) * depth * depth * size;
    let primes = 2 + (degree / 16.0) as usize;
    let degree = degree as usize;
    estimate.values = 2 * degree + 6 + (primes - 1) * (degree + 2) + 1;
    // The replay is shared: a further sum costs about a quarter.
    let sums = 1.0 + 0.25 * (request.sums.len().max(1) - 1) as f64;
    let value = sectors * fixed * groups.len() as f64 + boxes * sums;
    estimate.core_hours_per_value = value / 3600.0;
    // The fields of two primes are made while the sectors are learned.
    estimate.learn_core_hours = (2.0 * generation * sectors + 10.0 * boxes + value) / 3600.0;
    estimate.core_hours = estimate.learn_core_hours
        + generation * sectors * (primes - 1) as f64 / 3600.0
        + estimate.core_hours_per_value * estimate.values as f64;
    Ok(estimate)
}

/// Monomials of at most a degree.
fn monomials(variables: usize, degree: usize) -> f64 {
    (1..=variables).fold(1.0, |value, k| value * (degree + k) as f64 / k as f64)
}

#[cfg(test)]
mod tests {
    use super::super::sweep::SweepResult;
    use super::*;

    fn relations(again: &[&[i16]], sums: &[&[(&[i16], u64)]]) -> GroupRelations {
        GroupRelations {
            again: again.iter().map(|terminal| terminal.to_vec()).collect(),
            relations: sums
                .iter()
                .map(|sum| {
                    sum.iter()
                        .map(|(key, value)| (key.to_vec(), *value))
                        .collect()
                })
                .collect(),
            sweep: SweepResult {
                terminals: Vec::new(),
                sectors: Vec::new(),
                seconds: 0.0,
                processor_seconds: 0.0,
                dropped: 0,
                telescoped: false,
            },
        }
    }

    #[test]
    fn raised_sets_take_the_terminals_that_their_boxes_hold() {
        let given = vec![
            vec![vec![2, 1, 2, 0]],
            vec![vec![1, 3, 1, 0], vec![2, 1, 1, 0]],
        ];
        let found = [
            relations(
                &[&[2, 1, 2, 0]],
                &[&[(&[2, 1, 1, 0], 1), (&[1, 1, 1, 0], 2), (&[1, 1, 2, 0], 3)]],
            ),
            relations(
                &[&[1, 3, 1, 0], &[2, 1, 1, 0]],
                &[&[(&[1, 2, 0, 0], 1), (&[0, 1, 1, -1], 2)], &[]],
            ),
        ];
        let mut sets = given.clone();
        assert!(add_terminals(&given, &mut sets, &found));
        // Dots on lines 0 and 2; on lines 0 and 1; numerators everywhere; no corners.
        assert_eq!(
            sets,
            [
                vec![
                    vec![2, 1, 2, 0],
                    vec![0, 1, 1, -1],
                    vec![1, 1, 2, 0],
                    vec![2, 1, 1, 0]
                ],
                vec![
                    vec![1, 3, 1, 0],
                    vec![2, 1, 1, 0],
                    vec![0, 1, 1, -1],
                    vec![1, 2, 0, 0]
                ],
            ]
        );
        assert!(!add_terminals(&given, &mut sets, &found));
    }

    #[test]
    fn terminals_that_a_larger_box_could_reduce_are_reduced_again() {
        let terminals: [Vec<i16>; 6] = [
            vec![1, 1, 1, 1, 1, 0],
            vec![1, 1, 1, 1, 0, 0],
            vec![1, 1, 1, 0, 0, 0],
            vec![1, 1, 1, 0, 0, -2],
            vec![1, 2, 0, 0, 0, 0],
            vec![1, 1, 0, 0, 0, 0],
        ];
        let raw: BTreeSet<&Vec<i16>> = terminals.iter().collect();
        let of = |list: &[usize]| list.iter().map(|&i| terminals[i].clone()).collect();
        assert_eq!(reduced_again(&raw, false), of(&[0, 1, 3, 4]));
        assert_eq!(reduced_again(&raw, true), of(&[0, 1]));
        assert!(reduced_again(&BTreeSet::new(), false).is_empty());
    }

    #[test]
    fn a_value_takes_the_relations_that_count() {
        let (a, b, c, e): (&[i16], &[i16], &[i16], &[i16]) = (&[2, 1], &[1, 2], &[1, 1], &[0, 1]);
        let set = relations(
            &[a, b, c],
            &[&[(a, 1), (c, 5)], &[(a, 2), (c, 10)], &[(b, 1), (c, 1)]],
        );
        let group = relations(
            &[e],
            &[
                &[(e, 1), (c, 1)],
                &[(a, 1), (b, 1), (c, 6)],
                &[(c, 4)],
                &[(c, 8), (e, 0)],
            ],
        );
        let row = |sum: &[(&[i16], u64)]| -> Terminals {
            sum.iter()
                .map(|(key, value)| (key.to_vec(), *value))
                .collect()
        };
        let f: &[i16] = &[0, 2];
        let found = FoundRelations {
            groups: vec![group],
            sets: vec![set],
            set_nulls: vec![vec![row(&[(c, 2)]), row(&[(a, 3), (b, 1)])]],
            main_nulls: vec![row(&[(e, 1)]), row(&[(f, 1), (a, 1)]), row(&[(f, 2)])],
        };
        let needed = found.needed(1_000_003, &[1]);
        // The second terminal brings nothing, the third one does; the first null row
        // is then a relation that is known, the second one is new.
        assert_eq!(needed.added, [vec![c.to_vec()]]);
        assert_eq!(needed.nulls, 2);
        // Those of the set are known then, and one of the main sweep is new.
        assert_eq!((needed.set_nulls, needed.set_surplus), (0, 2));
        assert_eq!((needed.main_nulls, needed.main_surplus), (2, 2));
        assert_eq!(found.all().len(), 3 + 4 + 2 + 3);
        // Without raised sets there is nothing to wait for.
        let plain = FoundRelations::default().needed(1_000_003, &[]);
        assert_eq!((plain.set_surplus, plain.main_surplus), (usize::MAX, 0));
    }

    #[test]
    fn temporary_directories_are_new_and_removed() {
        let options = ExactOptions::default();
        let all: Vec<Directory> = (0..8).map(|_| Directory::new(&options).unwrap()).collect();
        let paths: BTreeSet<PathBuf> = all.iter().map(|one| one.path.clone()).collect();
        assert_eq!(paths.len(), all.len());
        assert!(paths.iter().all(|path| path.is_dir()));
        drop(all);
        assert!(paths.iter().all(|path| !path.exists()));
    }
}
