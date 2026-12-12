//! `rustred tangent-sweep --spec SPEC_JSON [--mode MODE] ... [--workers N]
//! [--output FILE] [--force]`.
//!
//! `--series` (with `--mode exact`, the default; T6 batch 2, opt-in): per prime one
//! series sweep at a point `d0` instead of a value per point, with `--series-orders N`
//! (first orders, default 64), `--series-surplus N` (unused orders of an accepted
//! Padé approximant, default 8, at least 1), `--series-block N` (push block width,
//! default 64), `--series-max-orders N` (default 16384); `--series-full-pade` (later
//! primes fit every coefficient in full, not with the known factors of its
//! denominator) and `--series-restart` (more orders at a point sweep from order 0,
//! not on from the shorter series), both for measurements. Every `--series-*` option
//! implies `--series`; options the reduction refuses (a surplus of 0, no orders) are
//! an invalid request. The plan, its files and the result file are those of the
//! scalar mode.
//!
//! Exit codes: 0 done; 1 a certificate or a verification failed (the report is
//! still written); 4 invalid request; 8 engine or execution failure; 9 points
//! are missing (`--mode finish`; the report lists them); 2 usage; 3 and 7 input
//! and output I/O.
use std::ffi::OsString;
use std::path::PathBuf;

use rustred::solver::tangent_sweep::{ExactSeriesOptions, PointRange};

use super::args::StreamPath;
use super::error::CliError;
use super::io::{preflight_output_destination, write_output};
use crate::TangentSweepMode;

pub(super) fn run(arguments: Vec<OsString>) -> Result<(), CliError> {
    let (mut spec, mut output, mut force, mut mode) = (None, None, false, None);
    let (mut prime_index, mut first, mut count) = (None, None, None);
    let (mut file, mut files, mut workers) = (None, Vec::new(), None);
    let (mut series, mut series_options) = (false, ExactSeriesOptions::default());
    let mut series_given = Vec::new();
    let mut arguments = arguments.into_iter();
    while let Some(option) = arguments.next() {
        let option = option
            .into_string()
            .map_err(|_| CliError::Input("non-UTF-8 option".into()))?;
        let mut value = || {
            arguments
                .next()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| CliError::Input(format!("option {option} needs a value")))
        };
        let number = |value: OsString| {
            value
                .to_str()
                .and_then(|text| text.parse::<usize>().ok())
                .ok_or_else(|| CliError::Input(format!("option {option} needs a number")))
        };
        match option.as_str() {
            "--spec" if spec.is_none() => spec = Some(PathBuf::from(value()?)),
            "--output" if output.is_none() => {
                let path = value()?;
                output = Some(if path == "-" {
                    StreamPath::Stdio
                } else {
                    StreamPath::File(path.into())
                });
            }
            "--force" if !force => force = true,
            "--mode" if mode.is_none() => mode = Some(value()?.to_string_lossy().into_owned()),
            "--workers" if workers.is_none() => workers = Some(number(value()?)?),
            "--prime-index" if prime_index.is_none() => prime_index = Some(number(value()?)?),
            "--first" if first.is_none() => first = Some(number(value()?)?),
            "--count" if count.is_none() => count = Some(number(value()?)?),
            "--points-file" if file.is_none() => file = Some(PathBuf::from(value()?)),
            "--points" => files.push(PathBuf::from(value()?)),
            "--series" if !series => series = true,
            "--series-full-pade" | "--series-restart" if !series_given.contains(&option) => {
                match option.as_str() {
                    "--series-full-pade" => series_options.known_denominators = false,
                    _ => series_options.extend = false,
                }
                series_given.push(option);
            }
            "--series-orders" | "--series-surplus" | "--series-block" | "--series-max-orders"
                if !series_given.contains(&option) =>
            {
                let number = number(value()?)?;
                match option.as_str() {
                    "--series-orders" => series_options.first_orders = number,
                    "--series-surplus" => series_options.surplus = number,
                    "--series-block" => series_options.block = number,
                    _ => series_options.max_orders = number,
                }
                series_given.push(option);
            }
            other => {
                return Err(CliError::Input(format!(
                    "unexpected tangent-sweep option {other:?}"
                )));
            }
        }
    }
    let spec = spec.ok_or_else(|| CliError::Input("tangent-sweep needs --spec".into()))?;
    let mode = mode.unwrap_or_else(|| "exact".into());
    let range = (prime_index, first, count);
    let only = |allowed: &str, given: bool| {
        if given && mode != allowed {
            Err(CliError::Input(format!(
                "an option of --mode {allowed} with --mode {mode}"
            )))
        } else {
            Ok(())
        }
    };
    only("points", range != (None, None, None) || file.is_some())?;
    only("finish", !files.is_empty())?;
    only("exact", series || !series_given.is_empty())?;
    let series = (series || !series_given.is_empty()).then_some(series_options);
    if let Some(options) = &series {
        options
            .validate()
            .map_err(|error| CliError::Input(format!("tangent-sweep: {error}")))?;
    }
    let mode = match mode.as_str() {
        "exact" => TangentSweepMode::Exact,
        "plan" => TangentSweepMode::Plan,
        "estimate" => TangentSweepMode::Estimate,
        "finish" => TangentSweepMode::Finish { files },
        "points" => match (range, file) {
            ((Some(prime_index), Some(first), Some(count)), Some(file)) => {
                TangentSweepMode::Points {
                    range: PointRange {
                        prime_index,
                        first,
                        count,
                    },
                    file,
                }
            }
            _ => {
                return Err(CliError::Input(
                    "--mode points needs --prime-index, --first, --count and --points-file".into(),
                ));
            }
        },
        other => return Err(CliError::Input(format!("unknown mode {other:?}"))),
    };
    // A spec that cannot be opened is an input failure, not a wrong request.
    std::fs::File::open(&spec)
        .map_err(|error| CliError::InputIo(format!("{}: {error}", spec.display())))?;
    let output = output.unwrap_or(StreamPath::Stdio);
    preflight_output_destination(&output, force)?;
    let outcome = crate::tangent_sweep_with_series(&spec, &mode, workers, series)?;
    let mut text = serde_json::to_string_pretty(&outcome.report)
        .map_err(|e| CliError::Input(e.to_string()))?;
    text.push('\n');
    write_output(&output, text.as_bytes(), force)?;
    match outcome.verdict {
        None => Ok(()),
        Some(incomplete) => Err(CliError::Verdict {
            incomplete,
            message: format!(
                "tangent-sweep: {}{}",
                outcome.report.status,
                outcome
                    .report
                    .message
                    .map_or(String::new(), |message| format!(": {message}"))
            ),
        }),
    }
}
