//! One value of the dimension and one prime of a tangent-field sweep: reduces
//! demands given as binary records to terminals.
//!
//! ```text
//! tangent_sweep_point --momenta rows.json --d D --prime P --out DIR
//!     --demand A.bin [--demand B.bin ...] [--nulls N] [--workers N]
//!     [--structures DIR] [--fields DIR] [--checkpoint DIR] [--certify N] [--seed N]
//!     [--top 0,1,...,13] [--eliminate K]
//! ```
//!
//! - `rows.json`: a JSON list of the momentum rows of the denominators (`k1 ..
//!   kL, q`, one list per denominator), the lines first;
//! - a demand file is a sequence of 28-byte records: one signed byte per
//!   denominator, then the coefficient as a little-endian 64-bit residue
//!   modulo P; a file is one right-hand side, in the order of the options;
//! - `--nulls N`: N further right-hand sides that are zero: random relations
//!   of every sector; they give the relations among the terminals;
//! - `--eliminate K`: after the sweep, eliminate the dependent terminals of the
//!   first K right-hand sides with the relations that the later ones give, which
//!   must be zero: K is at least the number of demands (fewer is refused, the
//!   other demands would be taken for relations) and at most the number of
//!   right-hand sides; with `K >= 2` right-hand sides 0 and 1 are compared.
//!
//! Output: `terminals_rhs<k>.tsv` (powers, coefficient), `report.json`.
//!
//! Exit codes: 0 when the sweep and all its checks passed; 1 for every refused
//! input, unreadable file, checkpoint or structure of another sweep, and for
//! every check that failed (the reason is one line on the standard error). Any
//! other code is a defect.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use rustred::family::IntegralFamily;
use rustred::input::{Compiler, Limits, LoweringLimits};
use rustred::solver::tangent_sweep::{
    CertificateOptions, Demand, NullRows, SweepCache, SweepCacheOptions, SweepOptions, SweepPoint,
    sweep,
};

struct Args {
    momenta: PathBuf,
    d: u64,
    prime: u64,
    demands: Vec<PathBuf>,
    out: PathBuf,
    nulls: usize,
    workers: usize,
    structures: Option<PathBuf>,
    fields: Option<PathBuf>,
    checkpoint: Option<PathBuf>,
    certify: usize,
    seed: u64,
    top: Option<Vec<usize>>,
    eliminate: usize,
}

fn parse() -> Result<Args, String> {
    let mut args = Args {
        momenta: PathBuf::new(),
        d: 0,
        prime: (1 << 61) - 1,
        demands: Vec::new(),
        out: PathBuf::new(),
        nulls: 0,
        workers: 8,
        structures: None,
        fields: None,
        checkpoint: None,
        certify: 1,
        seed: 7,
        top: None,
        eliminate: 0,
    };
    let mut argv = std::env::args().skip(1);
    while let Some(flag) = argv.next() {
        let mut value = || argv.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--momenta" => args.momenta = value()?.into(),
            "--d" => args.d = value()?.parse().map_err(|_| "bad --d")?,
            "--prime" => args.prime = value()?.parse().map_err(|_| "bad --prime")?,
            "--demand" => args.demands.push(value()?.into()),
            "--out" => args.out = value()?.into(),
            "--nulls" => args.nulls = value()?.parse().map_err(|_| "bad --nulls")?,
            "--workers" => args.workers = value()?.parse().map_err(|_| "bad --workers")?,
            "--structures" => args.structures = Some(value()?.into()),
            "--fields" => args.fields = Some(value()?.into()),
            "--checkpoint" => args.checkpoint = Some(value()?.into()),
            "--certify" => args.certify = value()?.parse().map_err(|_| "bad --certify")?,
            "--seed" => args.seed = value()?.parse().map_err(|_| "bad --seed")?,
            "--eliminate" => args.eliminate = value()?.parse().map_err(|_| "bad --eliminate")?,
            "--top" => {
                args.top = Some(
                    value()?
                        .split(',')
                        .map(|text| text.parse().map_err(|_| "bad --top".to_string()))
                        .collect::<Result<_, _>>()?,
                );
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    if args.demands.is_empty() || args.out.as_os_str().is_empty() {
        return Err("--demand and --out are required".into());
    }
    Ok(args)
}

/// The family of the momentum rows, all masses zero, `q.q = 1`.
fn family(rows: &[Vec<i64>]) -> Result<Arc<IntegralFamily>, String> {
    let columns = rows.first().map_or(0, Vec::len);
    if columns < 2 || rows.iter().any(|row| row.len() != columns) {
        return Err(
            "the momenta must be a list of rows of the same length (one entry per loop momentum and one for q)"
                .into(),
        );
    }
    let loops = columns - 1;
    let names: Vec<String> = (1..=loops).map(|l| format!("k{l}")).collect();
    let mut props = String::new();
    for (slot, row) in rows.iter().enumerate() {
        let mut momentum = String::new();
        for (column, &c) in row.iter().enumerate() {
            if c != 0 {
                let name = if column < loops {
                    names[column].as_str()
                } else {
                    "q"
                };
                momentum += &format!("{c:+}*{name}");
            }
        }
        props += &format!("  prop(D{},({momentum})^2,1),\n", slot + 1);
    }
    let source = format!(
        "I(\n  name(family),\n  loops({}),\n  externals(q),\n  dimension(d),\n{props}  gram(q,q,1)\n)",
        names.join(",")
    );
    let family = Compiler::new(Limits::default())
        .map_err(|e| e.to_string())?
        .compile_compact(&source, None)
        .map_err(|e| e.to_string())?
        .into_lowered(LoweringLimits::default())
        .map_err(|e| e.to_string())?
        .into_family();
    Ok(Arc::new(family))
}

fn read_demand(path: &PathBuf, slots: usize, prime: u64) -> Result<Demand, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() % (slots + 8) != 0 {
        return Err(format!("{}: not a sequence of records", path.display()));
    }
    let mut demand = Vec::with_capacity(bytes.len() / (slots + 8));
    for record in bytes.chunks_exact(slots + 8) {
        let powers: Vec<i16> = record[..slots]
            .iter()
            .map(|&byte| i16::from(byte as i8))
            .collect();
        let value = u64::from_le_bytes(
            record[slots..]
                .try_into()
                .map_err(|_| "a short record".to_string())?,
        );
        if value >= prime {
            return Err(format!(
                "{}: a coefficient is not a residue",
                path.display()
            ));
        }
        demand.push((powers, value));
    }
    Ok(demand)
}

/// User and system seconds of this process.
fn cpu_seconds() -> f64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/stat") else {
        return 0.0;
    };
    let Some(rest) = text.rfind(')') else {
        return 0.0;
    };
    let fields: Vec<&str> = text[rest + 1..].split_whitespace().collect();
    let tick = |i: usize| {
        fields
            .get(i)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    (tick(11) + tick(12)) / 100.0
}

fn run() -> Result<(), String> {
    let args = parse()?;
    let rows: Vec<Vec<i64>> = {
        let text = std::fs::read_to_string(&args.momenta).map_err(|e| e.to_string())?;
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let list = value.get("momenta").unwrap_or(&value);
        serde_json::from_value(list.clone()).map_err(|e| e.to_string())?
    };
    let slots = rows.len();
    let family = family(&rows)?;
    let point =
        SweepPoint::new(&family, args.prime, &[("d", args.d)]).map_err(|e| e.to_string())?;
    let demands: Vec<Demand> = args
        .demands
        .iter()
        .map(|path| read_demand(path, slots, args.prime))
        .collect::<Result<_, _>>()?;
    if args.eliminate > 0 {
        let rhs = demands.len() + args.nulls;
        if args.eliminate < demands.len() {
            return Err(format!(
                "--eliminate {} with {} demands: the demands from number {} on would be taken for relations",
                args.eliminate,
                demands.len(),
                args.eliminate
            ));
        }
        if args.eliminate > rhs {
            return Err(format!(
                "--eliminate {} with {rhs} right-hand sides",
                args.eliminate
            ));
        }
    }
    std::fs::create_dir_all(&args.out).map_err(|e| e.to_string())?;
    let options = SweepOptions {
        top: args
            .top
            .clone()
            .unwrap_or_else(|| (0..slots.min(14)).collect()),
        workers: args.workers,
        cache: Some(Arc::new(
            SweepCache::new(
                &family,
                SweepCacheOptions {
                    structures: args.structures.clone(),
                    more_structures: Vec::new(),
                    fields: args.fields.clone(),
                    keep_fields: false,
                },
            )
            .map_err(|e| e.to_string())?,
        )),
        checkpoints: args.checkpoint.clone(),
        certificate: (args.certify > 0).then(|| CertificateOptions {
            points: args.certify,
            ..CertificateOptions::default()
        }),
        seed: args.seed,
        nulls: NullRows {
            count: args.nulls,
            ..NullRows::default()
        },
        ..SweepOptions::default()
    };
    let started = Instant::now();
    let result = sweep(&family, &point, &demands, &options).map_err(|e| e.to_string())?;
    let cpu = cpu_seconds();
    for (index, terminals) in result.terminals.iter().enumerate() {
        let mut text = String::new();
        for (powers, value) in terminals {
            let list: Vec<String> = powers.iter().map(|p| p.to_string()).collect();
            text += &format!("{}\t{value}\n", list.join(" "));
        }
        std::fs::write(args.out.join(format!("terminals_rhs{index}.tsv")), text)
            .map_err(|e| e.to_string())?;
    }
    let mut report = serde_json::json!({
        "seconds": started.elapsed().as_secs_f64(),
        "process_cpu_seconds": cpu,
        "sector_seconds": result.processor_seconds,
        "dropped": result.dropped,
        "sectors": result.sectors,
        "terminals": result.terminals.iter().map(BTreeMap::len).collect::<Vec<_>>(),
    });
    if args.eliminate >= 1 {
        let eliminated = result
            .eliminate(args.prime, args.eliminate)
            .map_err(|e| e.to_string())?;
        let text = |terminals: &BTreeMap<Vec<i16>, u64>| {
            let mut text = String::new();
            for (powers, value) in terminals {
                let list: Vec<String> = powers.iter().map(|p| p.to_string()).collect();
                text += &format!("{}\t{value}\n", list.join(" "));
            }
            text
        };
        for (index, terminals) in eliminated.terminals.iter().enumerate() {
            std::fs::write(
                args.out.join(format!("independent_rhs{index}.tsv")),
                text(terminals),
            )
            .map_err(|e| e.to_string())?;
        }
        report["relations"] = eliminated.relations.into();
        report["independent"] = eliminated.independent.len().into();
        if args.eliminate >= 2 {
            let equal = eliminated.terminals[0] == eliminated.terminals[1];
            report["rhs0_equals_rhs1_on_independent_terminals"] = equal.into();
            println!("rhs 0 and 1 on the independent terminals: equal = {equal}");
        }
    }
    std::fs::write(
        args.out.join("report.json"),
        serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    println!(
        "{} s wall, {} s cpu, {} s sector seconds, {} sectors, {} terminals",
        started.elapsed().as_secs_f64(),
        cpu,
        result.processor_seconds,
        result.sectors.len(),
        result.terminals[0].len()
    );
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
