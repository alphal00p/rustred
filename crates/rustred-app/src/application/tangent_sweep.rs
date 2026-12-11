//! `rustred tangent-sweep`: exact reductions with the tangent-field sweep, from
//! a spec and a demand file, in one go or in pieces for a batch system
//! (`rustred::solver::tangent_sweep`, `rustred::propagator::sweep`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustred::family::IntegralFamily;
use rustred::propagator::sweep::{
    RESULT_FILE, SweepDemand, SweepFamilySpec, SweepReportFile, SweepSpec,
    TANGENT_SWEEP_SPEC_SCHEMA, keys_of,
};
use rustred::solver::SolverError;
use rustred::solver::tangent_sweep::{
    CertificateOptions, ExactOptions, ExactOutcome, ExactPlan, ExactRequest, ExactSeriesOptions,
    PointRange, compute_points, estimate_exact, finish_exact, plan_exact, reduce_exact,
};

use super::AppError;
use super::atomic_file::write_file_atomically;

/// What to do with a spec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TangentSweepMode {
    /// Everything.
    Exact,
    /// Learn the sectors and choose the terminals.
    Plan,
    /// The values at a range of points, appended to a file.
    Points { range: PointRange, file: PathBuf },
    /// Merge point files and reconstruct.
    Finish { files: Vec<PathBuf> },
    /// The rough cost.
    Estimate,
}

/// The report of a run.
pub struct TangentSweepOutcome {
    pub report: SweepReportFile,
    /// `Some(true)`: points are missing; `Some(false)`: a check failed.
    pub verdict: Option<bool>,
}

struct Prepared {
    request: ExactRequest,
    options: ExactOptions,
    demand: SweepDemand,
    digest: String,
    directory: PathBuf,
}

/// Run a spec. The result of a finished reduction is also written next to the
/// spec.
pub fn tangent_sweep(
    spec: &Path,
    mode: &TangentSweepMode,
) -> Result<TangentSweepOutcome, AppError> {
    tangent_sweep_with(spec, mode, None)
}

/// As [`tangent_sweep`], with another number of threads than the spec's. (It is
/// not a part of the digests.)
pub fn tangent_sweep_with(
    spec: &Path,
    mode: &TangentSweepMode,
    workers: Option<usize>,
) -> Result<TangentSweepOutcome, AppError> {
    tangent_sweep_with_series(spec, mode, workers, None)
}

/// As [`tangent_sweep_with`]; with `series` the exact reduction takes one series
/// sweep per prime ([`ExactOptions::series`], T6 batch 2). The plan and its files are
/// those of the scalar reduction; only [`TangentSweepMode::Exact`] takes series.
pub fn tangent_sweep_with_series(
    spec: &Path,
    mode: &TangentSweepMode,
    workers: Option<usize>,
    series: Option<ExactSeriesOptions>,
) -> Result<TangentSweepOutcome, AppError> {
    if series.is_some() && *mode != TangentSweepMode::Exact {
        return Err(AppError::input("series options need the mode exact"));
    }
    let mut prepared = prepare(spec)?;
    if let Some(workers) = workers {
        prepared.options.workers = workers;
    }
    prepared.options.series = series;
    let (request, options) = (&prepared.request, &prepared.options);
    let report =
        |status: &str| SweepReportFile::new(status, &prepared.digest, &prepared.demand.label);
    let plain = |report| {
        Ok(TangentSweepOutcome {
            report,
            verdict: None,
        })
    };
    match mode {
        TangentSweepMode::Estimate => {
            let estimate = estimate_exact(request).map_err(execution)?;
            plain(SweepReportFile {
                statistics: value(&estimate)?,
                ..report("estimate")
            })
        }
        TangentSweepMode::Plan => {
            let plan = match plan_exact(request, options) {
                Ok(plan) => plan,
                Err(error) => return refused(error, report("certificate-failed")),
            };
            plain(SweepReportFile {
                plan: Some(plan.digest().to_owned()),
                terminals: terminals(&plan),
                statistics: serde_json::json!({
                    "primes": plan.primes(),
                    "workers": options.workers,
                }),
                ..report("plan-only")
            })
        }
        TangentSweepMode::Points { range, file } => {
            let plan = known_plan(options)?;
            let points = match compute_points(request, &plan, options, *range, file) {
                Ok(points) => points,
                Err(error) => return refused(error, report("certificate-failed")),
            };
            let mut statistics = value(&points)?;
            statistics["workers"] = options.workers.into();
            plain(SweepReportFile {
                plan: Some(plan.digest().to_owned()),
                statistics,
                ..report("points")
            })
        }
        TangentSweepMode::Finish { files } => {
            let plan = known_plan(options)?;
            match finish_exact(request, &plan, options, files) {
                Ok(ExactOutcome::Missing(missing)) => Ok(TangentSweepOutcome {
                    report: SweepReportFile {
                        plan: Some(plan.digest().to_owned()),
                        missing,
                        ..report("missing-points")
                    },
                    verdict: Some(true),
                }),
                Ok(ExactOutcome::Done(reduction)) => finished(&prepared, &reduction),
                Err(error) => refused(error, report("verification-failed")),
            }
        }
        TangentSweepMode::Exact => match reduce_exact(request, options) {
            Ok(reduction) => finished(&prepared, &reduction),
            Err(error) => refused(error, report("verification-failed")),
        },
    }
}

/// The report of a finished reduction, also written as the result file.
fn finished(
    prepared: &Prepared,
    reduction: &rustred::solver::tangent_sweep::ExactReduction,
) -> Result<TangentSweepOutcome, AppError> {
    let plan = ExactPlan::read(work(&prepared.options)?).map_err(execution)?;
    let report = SweepReportFile {
        plan: plan.map(|plan| plan.digest().to_owned()),
        ..SweepReportFile::done(reduction, &prepared.demand.label, &prepared.demand.labels())
    };
    let mut text = serde_json::to_vec_pretty(&report)
        .map_err(|error| AppError::serialization(error.to_string()))?;
    text.push(b'\n');
    write_file_atomically(&prepared.directory.join(RESULT_FILE), &text, true)
        .map_err(AppError::execution)?;
    Ok(TangentSweepOutcome {
        report,
        verdict: None,
    })
}

/// A failed check is a verdict with a report, an invalid request an error.
fn refused(error: SolverError, report: SweepReportFile) -> Result<TangentSweepOutcome, AppError> {
    match error {
        SolverError::Certification(message) => Ok(TangentSweepOutcome {
            report: SweepReportFile {
                message: Some(message),
                ..report
            },
            verdict: Some(false),
        }),
        error => Err(execution(error)),
    }
}

fn execution(error: SolverError) -> AppError {
    match error {
        SolverError::InvalidInput(message) => AppError::input(message),
        error => AppError::execution(format!("tangent sweep: {error}")),
    }
}

fn value<T: serde::Serialize>(of: &T) -> Result<serde_json::Value, AppError> {
    serde_json::to_value(of).map_err(|error| AppError::serialization(error.to_string()))
}

fn terminals(plan: &ExactPlan) -> Vec<Vec<i64>> {
    plan.terminals()
        .iter()
        .map(|key| key.powers().to_vec())
        .collect()
}

fn work(options: &ExactOptions) -> Result<&Path, AppError> {
    options
        .directory
        .as_deref()
        .ok_or_else(|| AppError::input("no work directory"))
}

fn known_plan(options: &ExactOptions) -> Result<ExactPlan, AppError> {
    ExactPlan::read(work(options)?)
        .map_err(execution)?
        .ok_or_else(|| AppError::input("no plan in the work directory: run --mode plan first"))
}

fn read<T: for<'de> serde::Deserialize<'de>>(path: &Path) -> Result<T, AppError> {
    let text = std::fs::read(path)
        .map_err(|error| AppError::input(format!("{}: {error}", path.display())))?;
    serde_json::from_slice(&text)
        .map_err(|error| AppError::input(format!("{}: {error}", path.display())))
}

fn prepare(path: &Path) -> Result<Prepared, AppError> {
    let spec: SweepSpec = read(path)?;
    if spec.schema != TANGENT_SWEEP_SPEC_SCHEMA {
        return Err(AppError::schema(format!(
            "schema {:?}, expected {TANGENT_SWEEP_SPEC_SCHEMA:?}",
            spec.schema
        )));
    }
    let directory = path.parent().map_or_else(PathBuf::new, Path::to_path_buf);
    let family: Arc<IntegralFamily> = match &spec.family {
        SweepFamilySpec::Slots(slots) => slots
            .family()
            .map_err(|error| AppError::input(error.to_string()))?,
        SweepFamilySpec::Project(project) => {
            super::sector_box::load_family(&directory.join(project))?
        }
    };
    let demand: SweepDemand = read(&directory.join(&spec.demand))?;
    let sums = demand
        .sums(family.coefficient_context())
        .map_err(|message| AppError::input(format!("demand: {message}")))?;
    let mut request = ExactRequest::new(family, spec.top.clone(), sums);
    request.cut = spec.cut.clone();
    request.terminals = spec
        .terminals
        .choice()
        .map_err(|message| AppError::input(format!("terminals: {message}")))?;
    request.raised = spec
        .raised
        .iter()
        .map(|set| keys_of(set))
        .collect::<Result<_, _>>()
        .map_err(|message| AppError::input(format!("raised: {message}")))?;
    let rules = |message| AppError::input(format!("box rules: {message}"));
    if let Some(overrides) = &spec.box_rules {
        request.rules = overrides.apply(request.rules).map_err(rules)?;
    }
    if let Some(overrides) = &spec.relation_rules {
        request.relation_rules = overrides.apply(request.relation_rules).map_err(rules)?;
    }
    let digest = request.digest().map_err(execution)?;
    if digest != demand.digest {
        return Err(AppError::input(format!(
            "the demand's digest is {}, its content has {digest}",
            demand.digest
        )));
    }
    if spec.batch == 0 || spec.max_primes < 2 {
        return Err(AppError::input(
            "batch must be positive and max_primes at least 2",
        ));
    }
    let options = ExactOptions {
        workers: spec.workers,
        batch: spec.batch,
        certificate: (spec.certificate_points > 0).then(|| CertificateOptions {
            points: spec.certificate_points,
            ..CertificateOptions::default()
        }),
        directory: Some(directory.join(&spec.work)),
        max_primes: spec.max_primes,
        seed: spec.seed,
        ..ExactOptions::default()
    };
    Ok(Prepared {
        request,
        options,
        demand,
        digest,
        directory,
    })
}
