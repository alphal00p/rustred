//! `rustred tangent-sweep-data ACTION ...`: the files of a directory of sweep
//! data (`rustred::propagator::sweep_data`): bases, terminals on masters,
//! results by the digest of their demand, the index.
//!
//! ```text
//! seal       --input FILE --output FILE                     a basis or masters file: checked, digest set
//! masters    --library DIR --basis FILE --output FILE       the terminals of a basis through the library's tables
//!            [--rows DIR] [--workers N]                     (the sweep's terminal step, `PLibrary::sweep_terminals`:
//!            [--memory-gb N] [--trust-identity yes]         with DIR its rows are kept there and a stopped run
//!            [--threads N] [--group K]                      goes on; the rows of a sweep's directory are reused;
//!            [--replay-memory-gb G] [--replay-points P]     a package without a content digest needs
//!                                                           --trust-identity for DIR; N threads per terminal,
//!                                                           1 to 1024, default 1: from 2 on the forward walk
//!                                                           is the journaled pass (with RUSTRED_RESUME_DIR:
//!                                                           no saves inside the walk, its final state saved
//!                                                           at its end, a saved state continued pipelined);
//!                                                           RUSTRED_ORDERED_JOURNAL=off or
//!                                                           RUSTRED_ORDERED_FRONTIER_MEMSTATS: the
//!                                                           pipelined one, same rows (--group K too);
//!                                                           --workers 0 shares the CPUs out among terminals;
//!                                                           K terminals per request, each with its own row;
//!                                                           the replay's batches running together
//!                                                           hold at most G GiB of per-point arrays and P
//!                                                           points, whatever N: schedule only; without them
//!                                                           RUSTRED_REPLAY_MEMORY_GB / RUSTRED_REPLAY_POINTS,
//!                                                           if set, give the bound)
//! add-result --data DIR --result FILE                       a result.json into <family>/results/<digest16>.json
//!                                                           (on a basis with its terminals, else written through
//!                                                           the relations of the smallest basis that drops them)
//! index      --data DIR (--library DIR | --identity TEXT)   write INDEX.json
//! verify     --data DIR [--library DIR]                     open the data and check every file
//! digest     --library DIR --demand FILE                    the digest the library gives the demand's sums
//!                                                           (`PLibrary::sweep_digest`, what vakint keys on)
//! ```
//!
//! Exit codes: 0 done; 4 invalid input; 8 engine failure; 2 usage; 3 and 7
//! input and output I/O.
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustred::propagator::PresentationId;
use rustred::propagator::library::PLibrary;
use rustred::propagator::sweep::{PTerminalOptions, SweepReportFile, sum_labels};
use rustred::propagator::sweep_data::{
    PSweepData, RESULTS_DIRECTORY, SWEEP_BASIS_SCHEMA, SWEEP_DATA_INDEX, SealedFile,
    SweepBasisFile, SweepDataIndex, SweepMastersFile, TERMINAL_MASTERS_SCHEMA, coefficient_texts,
    write_json,
};

use super::error::CliError;
use crate::AppError;
use crate::propagator::{PLibraryOptions, PLibrarySource, load_p_library};

/// The options of one call.
#[derive(Default)]
struct Options {
    values: BTreeMap<String, String>,
}

impl Options {
    fn parse(arguments: Vec<OsString>, allowed: &[&str]) -> Result<Self, CliError> {
        let mut options = Self::default();
        let mut arguments = arguments.into_iter();
        while let Some(option) = arguments.next() {
            let option = option
                .into_string()
                .map_err(|_| CliError::Input("non-UTF-8 option".into()))?;
            if !allowed.contains(&option.as_str()) || options.values.contains_key(&option) {
                return Err(CliError::Input(format!(
                    "unexpected tangent-sweep-data option {option:?}"
                )));
            }
            let value = arguments
                .next()
                .and_then(|value| value.into_string().ok())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| CliError::Input(format!("option {option} needs a value")))?;
            options.values.insert(option, value);
        }
        Ok(options)
    }

    fn path(&self, name: &str) -> Result<PathBuf, CliError> {
        self.values
            .get(name)
            .map(PathBuf::from)
            .ok_or_else(|| CliError::Input(format!("tangent-sweep-data needs {name}")))
    }

    fn optional(&self, name: &str) -> Option<PathBuf> {
        self.values.get(name).map(PathBuf::from)
    }
}

pub(super) fn run(arguments: Vec<OsString>) -> Result<(), CliError> {
    let mut arguments = arguments.into_iter();
    let action = arguments
        .next()
        .and_then(|action| action.into_string().ok())
        .ok_or_else(|| CliError::Input("tangent-sweep-data needs an action".into()))?;
    let rest: Vec<OsString> = arguments.collect();
    let message = match action.as_str() {
        "seal" => seal(&Options::parse(rest, &["--input", "--output"])?)?,
        "masters" => masters(&Options::parse(
            rest,
            &[
                "--library",
                "--basis",
                "--output",
                "--rows",
                "--workers",
                "--memory-gb",
                "--trust-identity",
                "--threads",
                "--replay-memory-gb",
                "--replay-points",
                "--group",
            ],
        )?)?,
        "add-result" => add_result(&Options::parse(rest, &["--data", "--result"])?)?,
        "index" => index(&Options::parse(
            rest,
            &["--data", "--library", "--identity"],
        )?)?,
        "verify" => verify(&Options::parse(rest, &["--data", "--library"])?)?,
        "digest" => digest(&Options::parse(
            rest,
            &["--library", "--demand", "--presentation"],
        )?)?,
        other => {
            return Err(CliError::Input(format!(
                "unknown tangent-sweep-data action {other:?}"
            )));
        }
    };
    println!("{message}");
    Ok(())
}

fn read<T: for<'de> serde::Deserialize<'de>>(path: &Path) -> Result<T, CliError> {
    let bytes =
        std::fs::read(path).map_err(|e| CliError::InputIo(format!("{}: {e}", path.display())))?;
    serde_json::from_slice(&bytes).map_err(|e| CliError::Input(format!("{}: {e}", path.display())))
}

fn output_error(message: String) -> CliError {
    CliError::OutputIo(message)
}

fn input(message: impl std::fmt::Display) -> CliError {
    CliError::Input(message.to_string())
}

fn engine(message: impl std::fmt::Display) -> CliError {
    CliError::Application(AppError::execution(message.to_string()))
}

fn library(directory: &Path) -> Result<Arc<PLibrary>, CliError> {
    load_p_library(
        PLibrarySource::Directory(directory.to_owned()),
        &PLibraryOptions {
            verify_descent: false,
        },
    )
    .map_err(|e| input(format!("{}: {e}", directory.display())))
}

/// A coefficient `numerator / denominator` of a file, in lowest terms.
fn normal(numerator: &str, denominator: &str) -> Result<(String, String), CliError> {
    let context = rustred::algebra::CoefficientContext::try_new(["d"]).map_err(input)?;
    let limits = rustred::algebra::ExactAlgebraLimits::default();
    let part = |text: &str| {
        rustred::propagator::basis::parse_coefficient(&context, text, limits)
            .map_err(|error| input(format!("{error}")))
    };
    let denominator = part(denominator)?;
    if denominator.is_zero() {
        return Err(input("a zero denominator"));
    }
    let value = context
        .try_div(&part(numerator)?, &denominator, limits)
        .map_err(input)?;
    Ok(coefficient_texts(&value))
}

/// A basis or a masters file, with every coefficient read in the context of
/// the dimension and written in lowest terms.
fn seal(options: &Options) -> Result<String, CliError> {
    let path = options.path("--input")?;
    let output = options.path("--output")?;
    let value: serde_json::Value = read(&path)?;
    match value.get("schema").and_then(serde_json::Value::as_str) {
        Some(SWEEP_BASIS_SCHEMA) => {
            let mut basis: SweepBasisFile = serde_json::from_value(value).map_err(input)?;
            basis.family.family().map_err(input)?;
            for relation in &mut basis.relations {
                for (_, numerator, denominator) in &mut relation.terms {
                    (*numerator, *denominator) = normal(numerator, denominator)?;
                }
            }
            let basis = basis.seal().map_err(input)?;
            basis.check().map_err(input)?;
            write_json(&output, &basis).map_err(output_error)?;
            Ok(format!(
                "basis {} of {}: {} terminals, {} relations",
                basis.digest,
                basis.family.name,
                basis.terminals.len(),
                basis.relations.len()
            ))
        }
        Some(TERMINAL_MASTERS_SCHEMA) => {
            let mut masters: SweepMastersFile = serde_json::from_value(value).map_err(input)?;
            let one = |text: &str| -> Result<String, CliError> {
                let (numerator, denominator) = normal(text, "1")?;
                Ok(format!("({numerator})/({denominator})"))
            };
            for row in &mut masters.rows {
                for term in &mut row.terms {
                    term.coefficient = one(&term.coefficient)?;
                }
                for condition in &mut row.conditions {
                    *condition = one(condition)?;
                }
            }
            let masters = masters.seal().map_err(input)?;
            masters.check().map_err(input)?;
            write_json(&output, &masters).map_err(output_error)?;
            Ok(format!(
                "masters {} of {}: {} rows",
                masters.digest,
                masters.family,
                masters.rows.len()
            ))
        }
        other => Err(input(format!("{}: schema {other:?}", path.display()))),
    }
}

/// The presentation of a family name.
fn presentation(library: &PLibrary, family: &str) -> Result<PresentationId, CliError> {
    library
        .presentations()
        .iter()
        .position(|presentation| presentation.family.name() == family)
        .map(|index| PresentationId(index as u32))
        .ok_or_else(|| input(format!("the library has no presentation {family}")))
}

/// The terminals of a basis through the tables, by the sweep's terminal step;
/// with `--rows`, rows already in that directory are not reduced again (a package
/// without a content digest needs `--trust-identity` for that).
fn masters(options: &Options) -> Result<String, CliError> {
    // walk1 (batch-5 WK-1): the process's whole run is this reduction, so the
    // cache budget defaults to an eighth of the job's memory
    // (RUSTRED_P_CACHE_BUDGET_GB=off turns it off, =<GB> sets it). Set before
    // the library loads: the budget is read once, at its first use.
    rustred::propagator::cache_budget::set_budget_default_from_job_memory(true);
    // A bad RUSTRED_REPLAY_MEMORY_GB / RUSTRED_REPLAY_POINTS is refused before
    // any work (each request would refuse it at its start too).
    rustred::reduction::ModularCommon::check_replay_environment().map_err(input)?;
    let library = library(&options.path("--library")?)?;
    let basis: SweepBasisFile = read(&options.path("--basis")?)?;
    basis.check().map_err(input)?;
    let output = options.path("--output")?;
    let workers = match options.values.get("--workers") {
        Some(text) => text
            .parse::<usize>()
            .map_err(|_| input("--workers needs a number"))?,
        None => 1,
    };
    let memory_gb = match options.values.get("--memory-gb") {
        Some(text) => Some(
            text.parse::<f64>()
                .map_err(|_| input("--memory-gb needs a number"))?,
        ),
        None => None,
    };
    let threads = match options.values.get("--threads") {
        Some(text) => text
            .parse::<usize>()
            .ok()
            .filter(|&threads| threads > 0 && threads <= PTerminalOptions::MAX_THREADS)
            .ok_or_else(|| {
                input(format!(
                    "--threads needs a positive number up to {}",
                    PTerminalOptions::MAX_THREADS
                ))
            })?,
        None => 1,
    };
    let replay_memory_gb = match options.values.get("--replay-memory-gb") {
        Some(text) => Some(
            text.parse::<f64>()
                .ok()
                .filter(|gb| gb.is_finite() && *gb > 0.0)
                .ok_or_else(|| input("--replay-memory-gb needs a positive number"))?,
        ),
        None => None,
    };
    let replay_points = match options.values.get("--replay-points") {
        Some(text) => text
            .parse::<usize>()
            .ok()
            .filter(|&points| points > 0)
            .ok_or_else(|| input("--replay-points needs a positive number"))?,
        None => 0,
    };
    // opcount1 grouped rows: keys per request (1: every key its own request).
    let group = match options.values.get("--group") {
        Some(text) => text
            .parse::<usize>()
            .ok()
            .filter(|&group| group > 0)
            .ok_or_else(|| input("--group needs a positive number"))?,
        None => 1,
    };
    // --workers 0 shares the threads out (PTerminalOptions::workers); an
    // explicit count that asks for more threads than the process may use is
    // run as asked, but said.
    if let Ok(cpus) = std::thread::available_parallelism()
        && workers.saturating_mul(threads) > cpus.get()
    {
        eprintln!(
            "tangent-sweep-data masters: --workers {workers} x --threads {threads} = {} threads \
             on {} available CPUs (oversubscribed; --workers 0 shares them out)",
            workers.saturating_mul(threads),
            cpus.get()
        );
    }
    let id = presentation(&library, &basis.family.name)?;
    let keys = basis.keys().map_err(input)?;
    // memlow1 (review): a one-terminal basis is the process's whole run, so
    // the kernel memos go at the end of its forward pass (nothing later
    // rebuilds them); RUSTRED_P_RELEASE_KERNEL_MEMOS=0 keeps them.
    // opcount1 (piece 8): so is a basis that is ONE grouped request
    // (--group >= the terminal count): its joined forward pass releases them
    // before the channel replays. Should the channel replay fail, the
    // terminals are reduced one by one and rebuild what they use (time only:
    // the memo values are pure functions of their keys).
    if keys.len() == 1 || (group >= 2 && keys.len() <= group) {
        rustred::propagator::cache_budget::set_release_kernel_memos_default(true);
    }

    let reductions = library
        .sweep_terminals_with(
            id,
            &keys,
            &PTerminalOptions {
                workers,
                directory: options.optional("--rows").as_deref(),
                memory_gb,
                trust_identity: options
                    .values
                    .get("--trust-identity")
                    .is_some_and(|v| v == "yes"),
                threads,
                replay_points,
                replay_memory_gb,
                group,
            },
        )
        .map_err(engine)?;
    let masters = SweepMastersFile::of(
        &library,
        &basis.family.name,
        &keys.into_iter().zip(reductions).collect::<Vec<_>>(),
    )
    .map_err(engine)?;
    // The rows are read back as the store reads them.
    masters.reductions(&library).map_err(input)?;
    write_json(&output, &masters).map_err(output_error)?;
    Ok(format!(
        "masters {} of {}: {} rows",
        masters.digest,
        masters.family,
        masters.rows.len()
    ))
}

/// A finished result whose terminals are those of a basis of the data, its
/// coefficients written in lowest terms.
fn add_result(options: &Options) -> Result<String, CliError> {
    let data = options.path("--data")?;
    let path = options.path("--result")?;
    let mut report: SweepReportFile = read(&path)?;
    if report.status != "ok" || report.sums.is_empty() {
        return Err(input(format!(
            "{}: not a finished reduction",
            path.display()
        )));
    }
    let labels: Vec<String> = report.sums.iter().map(|sum| sum.label.clone()).collect();
    if labels != sum_labels(report.sums.len()) {
        return Err(input(format!(
            "{}: the sums are labelled {labels:?}, not in the order of the demand",
            path.display()
        )));
    }
    for sum in &mut report.sums {
        if sum.coefficients.len() != report.terminals.len() {
            return Err(input(format!(
                "{}: sum {:?} has {} coefficients for {} terminals",
                path.display(),
                sum.label,
                sum.coefficients.len(),
                report.terminals.len()
            )));
        }
        for coefficient in &mut sum.coefficients {
            *coefficient = normal(&coefficient.0, &coefficient.1)?;
        }
    }
    let mut bases = Vec::new();
    for entry in std::fs::read_dir(&data).map_err(|e| CliError::InputIo(e.to_string()))? {
        let family = entry.map_err(|e| CliError::InputIo(e.to_string()))?.path();
        if !family.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(&family).map_err(|e| CliError::InputIo(e.to_string()))? {
            let file = file.map_err(|e| CliError::InputIo(e.to_string()))?.path();
            let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with("basis") && name.ends_with(".json") {
                bases.push((family.clone(), read::<SweepBasisFile>(&file)?));
            }
        }
    }
    bases.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.digest.cmp(&b.1.digest)));
    // A basis with exactly the result's terminals; else the one with the
    // fewest terminals that writes every terminal of the result through its
    // own (a later basis whose relations drop some of them).
    let (family, basis) = match bases
        .iter()
        .find(|(_, basis)| basis.terminals == report.terminals)
    {
        Some((family, basis)) => (family, basis),
        None => {
            let (family, basis) = bases
                .iter()
                .filter(|(_, basis)| {
                    report.terminals.iter().all(|terminal| {
                        basis.terminals.contains(terminal)
                            || basis.relations.iter().any(|r| &r.dropped == terminal)
                    })
                })
                .min_by_key(|(_, basis)| basis.terminals.len())
                .ok_or_else(|| {
                    input(format!(
                        "{}: no basis of {} has its terminals or writes them through its own",
                        path.display(),
                        data.display()
                    ))
                })?;
            express_onto(&mut report, basis)?;
            (family, basis)
        }
    };
    let directory = family.join(RESULTS_DIRECTORY);
    std::fs::create_dir_all(&directory).map_err(|e| output_error(e.to_string()))?;
    let target = directory.join(format!(
        "{}.json",
        &report.digest[..16.min(report.digest.len())]
    ));
    if target.exists() {
        let old: SweepReportFile = read(&target)?;
        if old.digest != report.digest {
            return Err(input(format!(
                "{} holds the result of another demand",
                target.display()
            )));
        }
    }
    write_json(&target, &report).map_err(output_error)?;
    Ok(format!(
        "result {} ({} sums) on the basis {} of {}",
        report.digest,
        report.sums.len(),
        basis.digest,
        basis.family.name
    ))
}

/// The sums of a result written on the terminals of `basis` through its
/// relations, exactly; the statistics record the basis.
fn express_onto(report: &mut SweepReportFile, basis: &SweepBasisFile) -> Result<(), CliError> {
    let context = rustred::algebra::CoefficientContext::try_new(["d"]).map_err(input)?;
    let limits = rustred::algebra::ExactAlgebraLimits::default();
    let value = |(numerator, denominator): &(String, String)| {
        let part = |text: &str| {
            rustred::propagator::basis::parse_coefficient(&context, text, limits)
                .map_err(|error| input(format!("{error}")))
        };
        context
            .try_div(&part(numerator)?, &part(denominator)?, limits)
            .map_err(input)
    };
    let sums = report
        .sums
        .iter()
        .map(|sum| sum.coefficients.iter().map(value).collect())
        .collect::<Result<Vec<Vec<_>>, CliError>>()?;
    let expressed = basis
        .express(&context, &report.terminals, &sums)
        .map_err(input)?;
    for (sum, coefficients) in report.sums.iter_mut().zip(expressed) {
        sum.coefficients = coefficients.iter().map(coefficient_texts).collect();
    }
    report.terminals = basis.terminals.clone();
    if let Some(statistics) = report.statistics.as_object_mut() {
        statistics.insert("expressed_onto".into(), basis.digest.clone().into());
    }
    Ok(())
}

fn index(options: &Options) -> Result<String, CliError> {
    let data = options.path("--data")?;
    let identity = match (
        options.optional("--library"),
        options.values.get("--identity"),
    ) {
        (Some(directory), None) => library(&directory)?.identity(),
        (None, Some(identity)) => identity.clone(),
        _ => return Err(input("index needs one of --library and --identity")),
    };
    let index = SweepDataIndex::build(&data, &identity).map_err(input)?;
    write_json(&data.join(SWEEP_DATA_INDEX), &index).map_err(output_error)?;
    Ok(format!(
        "index of {}: {} families, {} results",
        data.display(),
        index.families.len(),
        index.results.len()
    ))
}

fn verify(options: &Options) -> Result<String, CliError> {
    let data = PSweepData::open(&options.path("--data")?).map_err(input)?;
    let library = match options.optional("--library") {
        Some(directory) => Some(library(&directory)?),
        None => None,
    };
    let checked = data.verify(library.as_deref()).map_err(input)?;
    Ok(format!(
        "verified {}: {checked} files, library {}",
        data.directory().display(),
        data.library_identity()
    ))
}

/// The digest of a demand's sums as keys of a presentation of the library (the
/// family named by `--presentation`, else the presentation whose family has
/// the demand's arity and holds every key, when it is the only one).
fn digest(options: &Options) -> Result<String, CliError> {
    let library = library(&options.path("--library")?)?;
    let path = options.path("--demand")?;
    let demand: rustred::propagator::sweep::SweepDemand = read(&path)?;
    let sums = demand
        .sums(library.coefficient_context())
        .map_err(|message| input(format!("{}: {message}", path.display())))?;
    let id = match options.values.get("--presentation") {
        Some(name) => presentation(&library, name)?,
        None => return Err(input("digest needs --presentation (a family name)")),
    };
    let request = rustred::propagator::sweep::PSweepRequest {
        presentation: id,
        rhs: &sums,
        options: rustred::propagator::sweep::PSweepOptions::default(),
    };
    let digest = library.sweep_digest(&request).map_err(input)?;
    Ok(format!(
        "{digest} ({} sums, {} keys; the demand file records {})",
        sums.len(),
        sums.iter().map(Vec::len).sum::<usize>(),
        demand.digest
    ))
}
