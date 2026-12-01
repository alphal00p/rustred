//! Coefficients of a sum of integrals on fixed independent terminals, exactly
//! in the dimension, from tangent-field sweeps at many values and primes.
//!
//! ```text
//! tangent_sweep_reconstruct MODE --momenta rows.json --demand FILE --basis FILE
//!     --structures DIR [--fields DIR] [--keep 0|1] [--workers N] [--cut 0,1] [--top 0,..,13]
//!     [--min-lines N] [--dot-margin LINES:MARGIN,..] [--relation-dot-margin ..]
//!     [--nulls N] [--null-dots LINE:POWER,..]
//!     [--again FILE] [--primes FILE] [--seed N] [--log DIR] --out DIR
//! MODE: learn  --d D --prime P
//!       value  --d D --prime P            (repeat --d for several values)
//!       probe  --prime P --first I --count N
//!       solve  [--max-primes N] [--verify-points N]
//! ```
//!
//! - `--demand`: lines `<sum> <powers ...> <integer>`, the sums numbered from 0;
//! - `--basis`, `--again`: a terminal per line (its powers);
//! - `--keep 0`: fields and rows do not stay in memory between sweeps (they need
//!   some tens of megabytes per sector);
//! - `learn` writes the structures of all sectors; `value` prints the
//!   coefficients at one point; `probe` computes the points `I .. I+N` of a
//!   prime and appends them to the log; `solve` reads the logs (`--log`, several),
//!   computes the points that are missing and reconstructs.
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use rustred::algebra::reconstruct::{
    BlackBox, FileProbeLog, PrimeBlackBox, ProbeLog, UnivariateOptions, probe_points,
    reconstruct_univariate,
};
use rustred::family::IntegralFamily;
use rustred::input::{Compiler, Limits, LoweringLimits};
use rustred::solver::tangent_sweep::{
    BoxRules, Demand, NullRows, RelationOptions, SweepCache, SweepCacheOptions, SweepFunction,
    SweepOptions, SweepPoint, SweepResult, SweepValue, TerminalBasis, value_points,
};

#[derive(Default)]
struct Args {
    mode: String,
    momenta: PathBuf,
    demand: PathBuf,
    basis: Option<PathBuf>,
    again: Option<PathBuf>,
    structures: PathBuf,
    fields: Option<PathBuf>,
    keep: bool,
    out: PathBuf,
    logs: Vec<PathBuf>,
    primes: Option<PathBuf>,
    d: Vec<u64>,
    prime: u64,
    first: usize,
    count: usize,
    workers: usize,
    cut: Vec<usize>,
    top: Option<Vec<usize>>,
    min_lines: usize,
    dot_margin: Vec<(usize, usize)>,
    relation_dot_margin: Option<Vec<(usize, usize)>>,
    nulls: usize,
    null_dots: Vec<(usize, usize)>,
    seed: u64,
    max_primes: usize,
    verify_points: usize,
}

type Pairs = Vec<(usize, usize)>;

fn numbers(text: &str) -> Result<Vec<usize>, String> {
    text.split(',')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().map_err(|_| format!("bad number {part}")))
        .collect()
}

fn pairs(text: &str) -> Result<Pairs, String> {
    text.split(',')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (a, b) = part.split_once(':').ok_or("expected a:b")?;
            Ok((
                a.parse().map_err(|_| "bad number")?,
                b.parse().map_err(|_| "bad number")?,
            ))
        })
        .collect()
}

fn parse(mut argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        mode: argv.next().ok_or("a mode is required")?,
        prime: (1 << 61) - 1,
        workers: 8,
        keep: true,
        min_lines: 1,
        nulls: 32,
        seed: 7,
        max_primes: 16,
        verify_points: 1,
        ..Args::default()
    };
    while let Some(flag) = argv.next() {
        let value = argv.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let int = || value.parse::<usize>().map_err(|_| format!("bad {flag}"));
        let long = || value.parse::<u64>().map_err(|_| format!("bad {flag}"));
        match flag.as_str() {
            "--momenta" => args.momenta = value.into(),
            "--demand" => args.demand = value.into(),
            "--basis" => args.basis = Some(value.into()),
            "--again" => args.again = Some(value.into()),
            "--structures" => args.structures = value.into(),
            "--keep" => args.keep = value != "0",
            "--fields" => args.fields = Some(value.into()),
            "--out" => args.out = value.into(),
            "--log" => args.logs.push(value.into()),
            "--primes" => args.primes = Some(value.into()),
            "--d" => args.d.push(long()?),
            "--prime" => args.prime = long()?,
            "--first" => args.first = int()?,
            "--count" => args.count = int()?,
            "--workers" => args.workers = int()?,
            "--cut" => args.cut = numbers(&value)?,
            "--top" => args.top = Some(numbers(&value)?),
            "--min-lines" => args.min_lines = int()?,
            "--dot-margin" => args.dot_margin = pairs(&value)?,
            "--relation-dot-margin" => args.relation_dot_margin = Some(pairs(&value)?),
            "--nulls" => args.nulls = int()?,
            "--null-dots" => args.null_dots = pairs(&value)?,
            "--seed" => args.seed = long()?,
            "--max-primes" => args.max_primes = int()?,
            "--verify-points" => args.verify_points = int()?,
            other => return Err(format!("unknown option {other}")),
        }
    }
    if !matches!(args.mode.as_str(), "learn" | "value" | "probe" | "solve") {
        return Err(format!("unknown mode {}", args.mode));
    }
    if args.workers == 0 {
        return Err("--workers must be positive".into());
    }
    if matches!(args.mode.as_str(), "learn" | "value") && args.d.is_empty() {
        return Err(format!("{} needs --d", args.mode));
    }
    if args.mode == "probe" && args.count == 0 {
        return Err("probe needs --count".into());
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
                let name = names.get(column).map_or("q", String::as_str);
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

fn read(path: &PathBuf) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn rows_of(path: &PathBuf) -> Result<Vec<Vec<i64>>, String> {
    read(path)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.split_whitespace()
                .map(|word| word.parse().map_err(|_| format!("bad number {word}")))
                .collect()
        })
        .collect()
}

fn terminals_of(path: &PathBuf, slots: usize) -> Result<Vec<Vec<i16>>, String> {
    rows_of(path)?
        .into_iter()
        .map(|row| {
            if row.len() != slots {
                return Err(format!("{}: {} powers", path.display(), row.len()));
            }
            row.into_iter()
                .map(|v| i16::try_from(v).map_err(|e| e.to_string()))
                .collect()
        })
        .collect()
}

/// `(powers, integer)` terms of every sum.
type Sums = Vec<Vec<(Vec<i16>, i64)>>;

fn sums_of(path: &PathBuf, slots: usize) -> Result<Sums, String> {
    let mut sums: Sums = Vec::new();
    for row in rows_of(path)? {
        if row.len() != slots + 2 || row[0] < 0 {
            return Err(format!("{}: a bad line", path.display()));
        }
        let index = row[0] as usize;
        if sums.len() <= index {
            sums.resize(index + 1, Vec::new());
        }
        let powers = row[1..=slots]
            .iter()
            .map(|&v| i16::try_from(v).map_err(|e| e.to_string()))
            .collect::<Result<_, _>>()?;
        sums[index].push((powers, row[slots + 1]));
    }
    Ok(sums)
}

/// The demands at a point.
fn demands_at(sums: &Sums, prime: u64) -> Vec<Demand> {
    sums.iter()
        .map(|sum| {
            sum.iter()
                .map(|(powers, value)| {
                    let residue = (i128::from(*value)).rem_euclid(i128::from(prime)) as u64;
                    (powers.clone(), residue)
                })
                .collect()
        })
        .collect()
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

/// Powers as text.
fn line(powers: &[i16]) -> String {
    powers
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Where the seconds of a value went.
fn summary(value: &SweepValue) -> String {
    let mut text = String::new();
    for (name, result) in [("sweep", &value.sweep), ("relations", &value.relations)] {
        let sum = |f: fn(&rustred::solver::tangent_sweep::SectorReport) -> f64| {
            result.sectors.iter().map(f).sum::<f64>()
        };
        text += &format!(
            "{name}: {} sectors ({} replayed), fields {:.1} tables {:.1} solve {:.1} (blocks {:.1} fronts {:.1} checks {:.1}) reduce {:.1} (adjoints {:.1} pushes {:.1}) total {:.1} s, {} terminals, {} pinched terms, {} pushed, {} dropped; ",
            result.sectors.len(),
            result.sectors.iter().filter(|s| s.replayed).count(),
            sum(|s| s.field_seconds),
            sum(|s| s.table_seconds),
            sum(|s| s.solve_seconds),
            sum(|s| s.block_seconds),
            sum(|s| s.front_seconds),
            sum(|s| s.check_seconds),
            sum(|s| s.reduce_seconds),
            sum(|s| s.adjoint_seconds),
            sum(|s| s.push_seconds),
            result.processor_seconds,
            result.terminals.first().map_or(0, |t| t.len()),
            result
                .sectors
                .iter()
                .map(|s| s.pinched_terms)
                .sum::<usize>(),
            result.sectors.iter().map(|s| s.pushed).sum::<usize>(),
            result.dropped
        );
    }
    text += &format!(
        "relations {}, checks {}",
        value.expressed.relations, value.expressed.checks
    );
    text
}

struct Job {
    args: Args,
    family: Arc<IntegralFamily>,
    sums: Sums,
    again: Vec<Vec<i16>>,
    slots: usize,
}

impl Job {
    fn rules(margins: &[(usize, usize)]) -> BoxRules {
        margins
            .iter()
            .fold(BoxRules::measured(), |rules, &(lines, margin)| {
                rules.with_dot_margin(lines, margin)
            })
    }

    fn options(&self) -> SweepOptions {
        let rules = Self::rules(&self.args.dot_margin);
        SweepOptions {
            top: self
                .args
                .top
                .clone()
                .unwrap_or_else(|| (0..self.slots.min(14)).collect()),
            min_lines: self.args.min_lines,
            rules,
            cut: self.args.cut.clone(),
            // `solve` runs bunches of points side by side in one pool.
            workers: match self.args.mode.as_str() {
                "solve" => 0,
                _ => self.args.workers,
            },
            certificate: None,
            replay_relations: 1_000,
            seed: self.args.seed,
            ..SweepOptions::default()
        }
    }

    fn relations(&self) -> RelationOptions {
        RelationOptions {
            nulls: NullRows {
                count: self.args.nulls,
                everywhere: true,
                dots: self.args.null_dots.clone(),
                ..NullRows::default()
            },
            again: self.again.clone(),
            groups: Vec::new(),
            raised: Vec::new(),
            raised_nulls: 0,
            rules: Self::rules(
                self.args
                    .relation_dot_margin
                    .as_ref()
                    .unwrap_or(&self.args.dot_margin),
            ),
            certificate: None,
        }
    }

    fn cache(&self) -> SweepCacheOptions {
        SweepCacheOptions {
            structures: Some(self.args.structures.clone()),
            more_structures: Vec::new(),
            fields: self.args.fields.clone(),
            keep_fields: self.args.keep,
        }
    }

    fn basis(&self) -> Result<TerminalBasis, String> {
        let path = self.args.basis.as_ref().ok_or("--basis is required")?;
        TerminalBasis::new(terminals_of(path, self.slots)?).map_err(|e| e.to_string())
    }

    /// The values on the basis at all points of `--d`, side by side.
    fn values(&self, learn: bool, cache: &Arc<SweepCache>) -> Result<(), String> {
        let started = Instant::now();
        let points = self
            .args
            .d
            .iter()
            .map(|&d| SweepPoint::new(&self.family, self.args.prime, &[("d", d)]))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let demands = vec![demands_at(&self.sums, self.args.prime); points.len()];
        let options = SweepOptions {
            cache: Some(cache.clone()),
            learn,
            ..self.options()
        };
        let basis = self.basis()?;
        let values = value_points(
            &self.family,
            &points,
            &demands,
            &basis,
            &options,
            &self.relations(),
        )
        .map_err(|e| e.to_string())?;
        for (d, value) in self.args.d.iter().zip(values) {
            let value = value.map_err(|e| e.to_string())?;
            let name = format!("{}_{d}", self.args.prime);
            let mut text = String::new();
            for (sum, coefficients) in value.expressed.coefficients.iter().enumerate() {
                for (terminal, coefficient) in basis.terminals().iter().zip(coefficients) {
                    text += &format!("{sum}\t{}\t{coefficient}\n", line(terminal));
                }
            }
            std::fs::write(self.args.out.join(format!("value_{name}.tsv")), text)
                .map_err(|e| e.to_string())?;
            self.sectors(&name, &value.sweep, &value.relations)?;
            println!("value d = {d}: {}", summary(&value));
        }
        println!(
            "{} values: {:.1} s wall, {:.1} s cpu of the process",
            points.len(),
            started.elapsed().as_secs_f64(),
            cpu_seconds()
        );
        Ok(())
    }

    /// Terminals and relations at one point, learning what is not known.
    fn single(&self, d: u64, learn: bool, cache: &Arc<SweepCache>) -> Result<(), String> {
        let started = Instant::now();
        let point = SweepPoint::new(&self.family, self.args.prime, &[("d", d)])
            .map_err(|e| e.to_string())?;
        let demands = demands_at(&self.sums, self.args.prime);
        let options = SweepOptions {
            cache: Some(cache.clone()),
            learn,
            ..self.options()
        };
        let relations = self.relations();
        let name = format!("{}_{d}", self.args.prime);
        let result =
            rustred::solver::tangent_sweep::sweep(&self.family, &point, &demands, &options)
                .map_err(|e| e.to_string())?;
        let (found, relation_sweep) =
            rustred::solver::tangent_sweep::relations(&self.family, &point, &options, &relations)
                .map_err(|e| e.to_string())?;
        self.sectors(&name, &result, &relation_sweep)?;
        for (file, list) in [("terminals", &result.terminals), ("relations", &found)] {
            let mut text = String::new();
            for (index, terms) in list.iter().enumerate() {
                for (powers, coefficient) in terms {
                    text += &format!("{index}\t{}\t{coefficient}\n", line(powers));
                }
            }
            std::fs::write(self.args.out.join(format!("{file}_{name}.tsv")), text)
                .map_err(|e| e.to_string())?;
        }
        let mut whole = result.clone();
        whole.terminals.extend(found);
        let eliminated = whole
            .eliminate(self.args.prime, self.sums.len())
            .map_err(|e| e.to_string())?;
        let mut text = String::new();
        for terminal in &eliminated.independent {
            text += &format!("{}\n", line(terminal));
        }
        std::fs::write(self.args.out.join(format!("independent_{name}.txt")), text)
            .map_err(|e| e.to_string())?;
        println!(
            "d = {d}: {:.1} s wall, {:.1} s cpu of the process; {} terminals, {} relations, {} independent; enlarged boxes {} + {}; sweep {:.1} s, relation sweep {:.1} s (sector seconds)",
            started.elapsed().as_secs_f64(),
            cpu_seconds(),
            result.terminals.iter().map(|t| t.len()).max().unwrap_or(0),
            eliminated.relations,
            eliminated.independent.len(),
            result.sectors.iter().filter(|s| s.enlarged > 0).count(),
            relation_sweep
                .sectors
                .iter()
                .filter(|s| s.enlarged > 0)
                .count(),
            result.processor_seconds,
            relation_sweep.processor_seconds,
        );
        Ok(())
    }

    /// The reports of all sectors, in a file.
    fn sectors(
        &self,
        name: &str,
        sweep: &SweepResult,
        relations: &SweepResult,
    ) -> Result<(), String> {
        let report = serde_json::json!({
            "sweep": sweep.sectors,
            "relations": relations.sectors,
        });
        std::fs::write(
            self.args.out.join(format!("sectors_{name}.json")),
            serde_json::to_vec(&report).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())
    }

    fn function(&self) -> Result<SweepFunction, String> {
        let sums = self.sums.clone();
        let count = sums.len();
        Ok(SweepFunction::new(
            self.family.clone(),
            "d",
            Arc::new(move |point: &SweepPoint| Ok(Some(demands_at(&sums, point.prime())))),
            count,
            self.basis()?,
            self.options(),
            self.relations(),
            self.cache(),
        )
        .map_err(|e| e.to_string())?
        .with_hook(Arc::new(|prime, x, value, seconds| {
            println!(
                "probe {prime} {x}: {seconds:.1} s wall, {:.1} + {:.1} s of sectors, {} relations, {} checks",
                value.sweep.processor_seconds,
                value.relations.processor_seconds,
                value.expressed.relations,
                value.expressed.checks
            );
        })))
    }

    /// Binds the probes to the family, the demand, the basis and the rules.
    fn key(&self) -> Result<[u8; 32], String> {
        let mut text = read(&self.args.momenta)?;
        text.push('|');
        text.push_str(&read(&self.args.demand)?);
        text.push('|');
        if let Some(path) = &self.args.basis {
            text += &read(path)?;
        }
        text += &format!(
            "|{:?}|{:?}|{:?}|{}",
            self.args.cut, self.args.top, self.args.dot_margin, self.args.min_lines
        );
        Ok(*blake3::hash(text.as_bytes()).as_bytes())
    }

    fn log(&self, dir: &PathBuf, outputs: usize) -> Result<FileProbeLog, String> {
        FileProbeLog::new(dir, self.key()?, outputs).map_err(|e| e.to_string())
    }

    fn probe(&self) -> Result<(), String> {
        let function = self.function()?;
        let dir = self.args.logs.first().ok_or("--log is required")?;
        let mut log = self.log(dir, function.outputs())?;
        let done: std::collections::HashSet<u64> = log
            .load(self.args.prime)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|(x, _)| x)
            .collect();
        let points: Vec<u64> = probe_points(
            UnivariateOptions::default().seed,
            self.args.prime,
            self.args.first + self.args.count,
        )
        .split_off(self.args.first)
        .into_iter()
        .filter(|x| !done.contains(x))
        .collect();
        let at = function.at_prime(self.args.prime).ok_or("no prime")?;
        for chunk in points.chunks(self.args.workers) {
            let results = at.probe(chunk);
            let records: Vec<(u64, Option<Vec<u64>>)> = chunk
                .iter()
                .copied()
                .zip(results.into_iter().map(Result::ok))
                .collect();
            if let Some(error) = function.error() {
                return Err(error);
            }
            log.record(self.args.prime, &records)
                .map_err(|e| e.to_string())?;
            println!(
                "{} of {} points, fields {:?}, cpu {:.0} s",
                records.len(),
                points.len(),
                at.statistics(),
                cpu_seconds()
            );
        }
        Ok(())
    }

    fn solve(&self) -> Result<(), String> {
        let function = self.function()?;
        let outputs = function.outputs();
        let primes: Option<Vec<u64>> = match &self.args.primes {
            Some(path) => Some(
                read(path)?
                    .split_whitespace()
                    .map(|word| word.parse().map_err(|_| format!("bad prime {word}")))
                    .collect::<Result<_, _>>()?,
            ),
            None => None,
        };
        // The first log receives the new probes; the others are copied into it.
        let dir = self.args.logs.first().ok_or("--log is required")?;
        let mut log = self.log(dir, outputs)?;
        for other in &self.args.logs[1..] {
            let mut source = self.log(other, outputs)?;
            for &prime in primes.as_ref().ok_or("several logs need --primes")? {
                let known: std::collections::HashSet<u64> = log
                    .load(prime)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .map(|(x, _)| x)
                    .collect();
                let new: Vec<_> = source
                    .load(prime)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .filter(|(x, _)| !known.contains(x))
                    .collect();
                if !new.is_empty() {
                    log.record(prime, &new).map_err(|e| e.to_string())?;
                }
            }
        }
        let terminals = self.basis()?.terminals().len();
        let options = UnivariateOptions {
            bunch: self.args.workers,
            parallel_bunches: 1,
            max_primes: self.args.max_primes,
            verify_points: self.args.verify_points,
            primes,
            groups: Some((0..outputs).map(|output| output / terminals).collect()),
            carry_denominators: true,
            split_denominators: true,
            ..UnivariateOptions::default()
        };
        let started = Instant::now();
        let result = reconstruct_univariate(&function, &function, &options, Some(&mut log))
            .map_err(|e| {
                format!(
                    "{e}{}",
                    function
                        .error()
                        .map_or(String::new(), |e| format!(" ({e})"))
                )
            })?;
        if let Some(error) = function.error() {
            return Err(format!("a value failed: {error}"));
        }
        for prime in &result.report.primes {
            println!("{prime:?}");
        }
        println!(
            "{} functions, degrees {} / {}, primes per function at most {}, known denominators {}, verifications {:?}, probes {:.0} s, reconstruction {:.1} s, verification {:.0} s, wall {:.0} s, cpu {:.0} s",
            result.report.functions,
            result.report.max_numerator_degree,
            result.report.max_denominator_degree,
            result.report.max_primes_per_function,
            result.report.known_denominators,
            result.report.verifications,
            result.report.probe_seconds,
            result.report.reconstruction_seconds,
            result.report.verification_seconds,
            started.elapsed().as_secs_f64(),
            cpu_seconds()
        );
        // `<sum> TAB <powers> TAB <numerator> TAB <denominator>`, coefficients
        // of rising degree as rationals.
        let mut text = String::new();
        for (output, function) in result.functions.iter().enumerate() {
            let list = |values: &[symbolica::domains::rational::Rational]| {
                values
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let powers: Vec<String> = self.basis()?.terminals()[output % terminals]
                .iter()
                .map(|p| p.to_string())
                .collect();
            text += &format!(
                "{}\t{}\t{}\t{}\n",
                output / terminals,
                powers.join(" "),
                list(&function.numerator),
                list(&function.denominator)
            );
        }
        std::fs::write(self.args.out.join("exact.tsv"), text).map_err(|e| e.to_string())
    }
}

fn run() -> Result<(), String> {
    let args = parse(std::env::args().skip(1))?;
    let rows: Vec<Vec<i64>> =
        serde_json::from_str(&read(&args.momenta)?).map_err(|e| e.to_string())?;
    let slots = rows.len();
    let job = Job {
        family: family(&rows)?,
        sums: sums_of(&args.demand, slots)?,
        again: match &args.again {
            Some(path) => terminals_of(path, slots)?,
            None => Vec::new(),
        },
        slots,
        args,
    };
    if !job.args.out.as_os_str().is_empty() {
        std::fs::create_dir_all(&job.args.out).map_err(|e| e.to_string())?;
    }
    match job.args.mode.as_str() {
        "learn" | "value" => {
            let cache =
                Arc::new(SweepCache::new(&job.family, job.cache()).map_err(|e| e.to_string())?);
            let learn = job.args.mode == "learn";
            if job.args.basis.is_some() {
                job.values(learn, &cache)?;
            } else {
                for &d in &job.args.d {
                    job.single(d, learn, &cache)?;
                }
            }
            println!(
                "fields {:?}, cpu {:.1} s",
                cache.statistics(),
                cpu_seconds()
            );
            Ok(())
        }
        "probe" => job.probe(),
        "solve" => rayon::ThreadPoolBuilder::new()
            .num_threads(job.args.workers)
            .build()
            .map_err(|e| e.to_string())?
            .install(|| job.solve()),
        other => Err(format!("unknown mode {other}")),
    }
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

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn arguments_without_work_are_refused() {
        let parsed = |text: &str| parse(text.split(' ').map(str::to_owned)).map(|_| ());
        let refused = |text: &str, reason: &str| {
            assert!(parsed(text).unwrap_err().contains(reason), "{text}");
        };
        assert_eq!(parsed("value --d 7"), Ok(()));
        assert_eq!(parsed("probe --count 3 --workers 2"), Ok(()));
        refused("probe --count 3 --workers 0", "--workers");
        refused("value --prime 7", "--d");
        refused("learn", "--d");
        refused("probe --first 3", "--count");
        refused("values --d 7", "values");
    }
}
