//! A series sweep of a sweep spec (T6): one factorisation per sector at `d0`
//! and the demand as a truncated series in `t = d - d0`, against the sweep of
//! values at `d1`.
//!
//! ```text
//! tangent_sweep_series --spec SPEC.json --out DIR [--orders N] [--push-block-width B]
//!     [--chunk-orders none,K,...] [--workers W] [--prime P] [--d0 X] [--d1 Y]
//!     [--group L1,L2] [--cut L1,..] [--individual] [--max-terms K] [--gate-sample K]
//!     [--perturb] [--skip-base] [--structures DIR] [--fields DIR] [--no-keep-fields]
//!     [--field-cache-gib G] [--no-prefetch] [--learn-only]
//! ```
//!
//! `--field-cache-gib G`: the encoded fields kept in memory with `--no-keep-fields`
//! (default `SweepCache`'s); `--no-prefetch`: no fields made ahead of their level
//! (`SweepOptions::prefetch_fields`); `--learn-only`: step 1 only (a scaling
//! measurement), with its report. The report has a digest of the terminals of the
//! learn (blake3 of every right-hand side's terminals and values: equal digests,
//! equal results, nothing physical printed) and the cache's counts.
//!
//! Steps, in one process with one cache of fields, rows and structures:
//! 1. `learn_d0`: the sweep of values at `d0` (learns every sector);
//! 2. `base_d0_replay`: the same, replaying (must equal step 1);
//! 3. `series_d0[_k<K>]`: the series sweep of `N` orders at `d0`, replaying, once
//!    per entry of `--chunk-orders` (`none`: one chunk); every run after the first
//!    must give the same terminals, bit for bit;
//! 4. `base_d1`: the sweep of values at `d1`, replaying (not with `--skip-base`);
//! 5. the gate: every terminal of the first series run is Pade-reconstructed
//!    (`rustred::algebra::reconstruct::pade`), evaluated at `t1 = d1 - d0` and
//!    compared with step 4; order 0 is compared with step 1. Control (a): each
//!    series cut one order below what its approximant uses must give another
//!    value at `d1`;
//! 6. `series_d0_perturbed` (with `--perturb`): control (b), order 1 of the
//!    first demand term changed by one must change a reconstructed terminal.
//!
//! Exit code 0 when the gate, the chunked runs and both controls pass (a control
//! that did not run passes), 1 when one of them fails, 2 on an error.
//!
//! `--group L1,L2`: only the demand terms whose dotted lines are among these
//! lines (one dot group). `--cut`: the sweep's cut. `--individual`: every demand
//! term is its own right-hand side. Only physics-free data is written
//! (`report.json`, `terminals.tsv`): terminals' powers, degrees, match flags,
//! timings, operation counts, memory; no coefficient.
//!
//! Exit codes: 0 when the gate passed (or there is no base) and every chunked
//! run equals the first; 1 when a check failed; 2 for a refused input or a
//! failed sweep.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use rustred::algebra::reconstruct::{Pade, Zp, pade, series_quotient, taylor_shift};
use rustred::propagator::sweep::{SweepDemand, SweepFamilySpec, SweepSpec};
use rustred::solver::tangent_sweep::{
    BoxRules, Demand, SeriesOptions, SeriesReport, SweepCache, SweepCacheOptions, SweepOptions,
    SweepPoint, SweepResult, sweep,
};
use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
use symbolica::domains::{Field, RingOps};
use symbolica::prelude::Ring;

/// A demand term: its powers, and the numerator and denominator of its
/// coefficient (polynomials in `d`, modulo p).
type Term = (Vec<i16>, Vec<Zp>, Vec<Zp>);

struct Args {
    spec: PathBuf,
    out: PathBuf,
    group: Option<Vec<usize>>,
    cut: Vec<usize>,
    orders: usize,
    push_block_width: usize,
    chunks: Vec<Option<usize>>,
    workers: usize,
    prime: u64,
    d0: u64,
    d1: u64,
    perturb: bool,
    skip_base: bool,
    max_terms: usize,
    gate_sample: usize,
    structures: Option<PathBuf>,
    fields: Option<PathBuf>,
    keep_fields: bool,
    individual: bool,
    field_cache_gib: Option<f64>,
    prefetch: bool,
    learn_only: bool,
}

fn list(text: &str) -> Result<Vec<usize>, String> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    text.split(',')
        .map(|item| item.parse().map_err(|_| format!("bad list {text}")))
        .collect()
}

fn chunk_list(text: &str) -> Result<Vec<Option<usize>>, String> {
    text.split(',')
        .map(|item| match item {
            "none" => Ok(None),
            number => number
                .parse()
                .map(Some)
                .map_err(|_| format!("bad --chunk-orders {text}")),
        })
        .collect()
}

fn parse() -> Result<Args, String> {
    let mut args = Args {
        spec: PathBuf::new(),
        out: PathBuf::new(),
        group: None,
        cut: Vec::new(),
        orders: 64,
        push_block_width: SeriesOptions::DEFAULT_PUSH_BLOCK_WIDTH,
        chunks: vec![None],
        workers: 1,
        prime: (1 << 61) - 1,
        d0: 1_234_567_890_123_456_789,
        d1: 987_654_321_987_654_321,
        perturb: false,
        skip_base: false,
        max_terms: usize::MAX,
        gate_sample: usize::MAX,
        structures: None,
        fields: None,
        keep_fields: true,
        individual: false,
        field_cache_gib: None,
        prefetch: true,
        learn_only: false,
    };
    let mut argv = std::env::args().skip(1);
    while let Some(flag) = argv.next() {
        let mut value = || argv.next().ok_or_else(|| format!("{flag} needs a value"));
        let number = |text: String| {
            text.parse::<u64>()
                .map_err(|_| format!("bad number {text}"))
        };
        match flag.as_str() {
            "--spec" => args.spec = value()?.into(),
            "--out" => args.out = value()?.into(),
            "--group" => args.group = Some(list(&value()?)?),
            "--cut" => args.cut = list(&value()?)?,
            "--orders" => args.orders = number(value()?)? as usize,
            "--push-block-width" => args.push_block_width = number(value()?)? as usize,
            "--chunk-orders" => args.chunks = chunk_list(&value()?)?,
            "--workers" => args.workers = number(value()?)? as usize,
            "--prime" => args.prime = number(value()?)?,
            "--d0" => args.d0 = number(value()?)?,
            "--d1" => args.d1 = number(value()?)?,
            "--max-terms" => args.max_terms = number(value()?)? as usize,
            "--gate-sample" => args.gate_sample = number(value()?)? as usize,
            "--structures" => args.structures = Some(value()?.into()),
            "--fields" => args.fields = Some(value()?.into()),
            "--no-keep-fields" => args.keep_fields = false,
            "--field-cache-gib" => {
                let text = value()?;
                args.field_cache_gib = Some(
                    text.parse::<f64>()
                        .ok()
                        .filter(|gib| gib.is_finite() && *gib >= 0.0)
                        .ok_or_else(|| format!("bad --field-cache-gib {text}"))?,
                );
            }
            "--no-prefetch" => args.prefetch = false,
            "--learn-only" => args.learn_only = true,
            "--individual" => args.individual = true,
            "--perturb" => args.perturb = true,
            "--skip-base" => args.skip_base = true,
            other => return Err(format!("unknown option {other}")),
        }
    }
    if args.spec.as_os_str().is_empty() || args.out.as_os_str().is_empty() {
        return Err("--spec and --out are required".into());
    }
    if args.chunks.is_empty() {
        return Err("--chunk-orders needs at least one entry".into());
    }
    Ok(args)
}

/// A decimal integer (with sign) modulo the field's prime.
fn decimal(field: &Zp64, text: &str) -> Zp {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let ten = field.to_element(10);
    let mut value = field.zero();
    for digit in digits.bytes() {
        value = field.mul(&value, &ten);
        field.add_assign(&mut value, &field.to_element(u64::from(digit - b'0')));
    }
    if negative { field.neg(&value) } else { value }
}

/// The coefficients (from degree zero) of a univariate integer polynomial
/// modulo the field's prime.
fn polynomial(
    field: &Zp64,
    poly: &symbolica::prelude::MultivariatePolynomial<symbolica::prelude::IntegerRing, u16>,
) -> Result<Vec<Zp>, String> {
    let mut out: Vec<Zp> = Vec::new();
    for monomial in poly {
        if monomial.exponents.iter().skip(1).any(|&e| e != 0) {
            return Err("a coefficient depends on more than one variable".into());
        }
        let degree = monomial.exponents.first().copied().unwrap_or(0) as usize;
        if out.len() <= degree {
            out.resize(degree + 1, field.zero());
        }
        field.add_assign(
            &mut out[degree],
            &decimal(field, &monomial.coefficient.to_string()),
        );
    }
    Ok(out)
}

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

fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            text.lines()
                .find(|line| line.starts_with("VmHWM:"))
                .and_then(|line| line.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
        })
        .unwrap_or(0)
}

/// Reset the peak resident set of the process (Linux).
fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

struct Step {
    name: String,
    wall: f64,
    cpu: f64,
    peak_kib: u64,
}

/// A digest of the terminals of a sweep: blake3 of every right-hand side's terminals
/// (powers and values, in order). Equal digests, equal results; nothing physical is
/// printed.
fn terminal_digest(result: &SweepResult) -> String {
    let mut hasher = blake3::Hasher::new();
    for (index, terminals) in result.terminals.iter().enumerate() {
        hasher.update(&(index as u64).to_le_bytes());
        hasher.update(&(terminals.len() as u64).to_le_bytes());
        for (powers, value) in terminals {
            for power in powers {
                hasher.update(&power.to_le_bytes());
            }
            hasher.update(&value.to_le_bytes());
        }
    }
    hasher.finalize().to_hex().to_string()
}

/// The counts of the cache of fields.
fn cache_json(cache: &SweepCache) -> serde_json::Value {
    let s = cache.statistics();
    serde_json::json!({
        "fields_from_memory": s.fields_from_memory, "fields_from_files": s.fields_from_files,
        "fields_generated": s.fields_generated, "fields_from_encoded": s.fields_from_encoded,
        "fields_prefetched": s.fields_prefetched, "prefetch_waits": s.prefetch_waits,
        "fields_handed": s.fields_handed, "encoded_field_bytes": s.encoded_field_bytes,
        "handed_field_bytes": s.handed_field_bytes,
    })
}

fn timed<T>(steps: &mut Vec<Step>, name: &str, work: impl FnOnce() -> T) -> T {
    reset_peak();
    let wall = Instant::now();
    let cpu = cpu_seconds();
    let out = work();
    let step = Step {
        name: name.into(),
        wall: wall.elapsed().as_secs_f64(),
        cpu: cpu_seconds() - cpu,
        peak_kib: peak_rss_kib(),
    };
    eprintln!(
        "[series] {} wall {:.2}s cpu {:.2}s peak {:.2} GiB",
        step.name,
        step.wall,
        step.cpu,
        step.peak_kib as f64 / 1048576.0
    );
    steps.push(step);
    out
}

/// FNV-1a of the powers (a fixed, physics-free sample order).
fn key_hash(key: &[i16]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &v in key {
        for b in v.to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// The keys the gate checks: every key of the top sector's line count, and per
/// smaller line count the `sample` keys of smallest hash (all if fewer).
fn select_keys(keys: Vec<Vec<i16>>, top: &[usize], sample: usize) -> Vec<Vec<i16>> {
    let lines = |key: &Vec<i16>| top.iter().filter(|&&l| key[l] > 0).count();
    let mut buckets: BTreeMap<usize, Vec<(u64, Vec<i16>)>> = BTreeMap::new();
    for key in keys {
        buckets
            .entry(lines(&key))
            .or_default()
            .push((key_hash(&key), key));
    }
    let mut out = Vec::new();
    for (count, mut list) in buckets {
        if count < top.len() && list.len() > sample {
            list.sort();
            list.truncate(sample);
        }
        out.extend(list.into_iter().map(|(_, key)| key));
    }
    out
}

/// The series sums over the sectors of a run (and the chunks).
fn series_totals(result: &SweepResult) -> serde_json::Value {
    let reports: Vec<&SeriesReport> = result
        .sectors
        .iter()
        .filter_map(|sector| sector.series.as_ref())
        .collect();
    let sum = |f: fn(&SeriesReport) -> f64| reports.iter().map(|r| f(r)).sum::<f64>();
    let count = |f: fn(&SeriesReport) -> u64| reports.iter().map(|r| f(r)).sum::<u64>();
    serde_json::json!({
        "sector_reports": reports.len(),
        "chunks": reports.iter().map(|r| r.first_order).collect::<std::collections::BTreeSet<_>>().len(),
        "replay_seconds": result.sectors.iter().map(|s| s.solve_seconds).sum::<f64>(),
        "reduce_seconds": result.sectors.iter().map(|s| s.reduce_seconds).sum::<f64>(),
        "field_seconds": result.sectors.iter().map(|s| s.field_seconds).sum::<f64>(),
        "table_seconds": result.sectors.iter().map(|s| s.table_seconds).sum::<f64>(),
        "correction_seconds": sum(|r| r.correction_seconds),
        "adjoint_seconds": sum(|r| r.adjoint_seconds),
        "push_seconds": sum(|r| r.push_seconds),
        "correction_terms": count(|r| r.correction_terms),
        "adjoint_events": count(|r| r.adjoint_events),
        "adjoint_terms": count(|r| r.adjoint_terms),
        "used": count(|r| r.used),
        "push_terms": count(|r| r.push_terms),
        "sweep_seconds": result.seconds,
        "processor_seconds": result.processor_seconds,
    })
}

/// Per sector of a sweep of values: replay and reduction seconds.
fn value_totals(result: &SweepResult) -> serde_json::Value {
    serde_json::json!({
        "sectors": result.sectors.len(),
        "solve_seconds": result.sectors.iter().map(|s| s.solve_seconds).sum::<f64>(),
        "reduce_seconds": result.sectors.iter().map(|s| s.reduce_seconds).sum::<f64>(),
        "adjoint_seconds": result.sectors.iter().map(|s| s.adjoint_seconds).sum::<f64>(),
        "push_seconds": result.sectors.iter().map(|s| s.push_seconds).sum::<f64>(),
        "field_seconds": result.sectors.iter().map(|s| s.field_seconds).sum::<f64>(),
        "table_seconds": result.sectors.iter().map(|s| s.table_seconds).sum::<f64>(),
        "sweep_seconds": result.seconds,
        "processor_seconds": result.processor_seconds,
    })
}

/// The approximant of one terminal's series and its value at `t1`.
fn reconstructed(field: &Zp64, series: &[Zp], t1: &Zp) -> Option<(Pade, Zp)> {
    let found = pade(field, series)?;
    let value = found.evaluate(field, t1)?;
    Some((found, value))
}

fn run() -> Result<bool, String> {
    let args = parse()?;
    std::fs::create_dir_all(&args.out).map_err(|e| e.to_string())?;
    let p = args.prime;
    let field = Zp64::new(p);
    let element = |value: u64| field.to_element(value % p);
    let text = std::fs::read(&args.spec).map_err(|e| e.to_string())?;
    let spec: SweepSpec = serde_json::from_slice(&text).map_err(|e| e.to_string())?;
    let family = match &spec.family {
        SweepFamilySpec::Slots(slots) => slots.family().map_err(|e| e.to_string())?,
        SweepFamilySpec::Project(_) => return Err("a project family is not supported here".into()),
    };
    let dir = args.spec.parent().map(PathBuf::from).unwrap_or_default();
    let demand_text = std::fs::read(dir.join(&spec.demand)).map_err(|e| e.to_string())?;
    let demand: SweepDemand = serde_json::from_slice(&demand_text).map_err(|e| e.to_string())?;
    let sums = demand.sums(family.coefficient_context())?;
    let slots = family.denominator_count();
    let cut_mask: u64 = args.cut.iter().fold(0, |m, &l| m | 1 << l);
    // Terms per sum: powers, numerator and denominator modulo p, filtered.
    let mut terms: Vec<Vec<Term>> = Vec::new();
    let mut kept = 0usize;
    let mut total = 0usize;
    for sum in &sums {
        let mut own = Vec::new();
        for (key, coefficient) in sum {
            total += 1;
            let powers: Vec<i16> = key.powers().iter().map(|&v| v as i16).collect();
            let sector: u64 = spec
                .top
                .iter()
                .filter(|&&l| powers[l] > 0)
                .fold(0, |m, &l| m | 1 << l);
            if sector & cut_mask != cut_mask {
                continue;
            }
            if let Some(group) = &args.group
                && !(0..slots).all(|s| powers[s] <= 1 || group.contains(&s))
            {
                continue;
            }
            if own.len() >= args.max_terms {
                continue;
            }
            own.push((
                powers,
                polynomial(&field, &coefficient.numerator)?,
                polynomial(&field, &coefficient.denominator)?,
            ));
        }
        kept += own.len();
        terms.push(own);
    }
    if args.individual {
        terms = terms.into_iter().flatten().map(|term| vec![term]).collect();
    }
    eprintln!(
        "[series] demand terms {total}, kept {kept} (group {:?}, cut {:?}), right-hand sides {}",
        args.group,
        args.cut,
        terms.len()
    );
    let value_at = |d: u64| -> Result<Vec<Demand>, String> {
        let d = element(d);
        terms
            .iter()
            .map(|list| {
                list.iter()
                    .map(|(powers, numerator, denominator)| {
                        let below =
                            rustred::algebra::reconstruct::poly::horner(&field, denominator, &d);
                        if field.is_zero(&below) {
                            return Err("a denominator vanishes at the point".to_string());
                        }
                        let above =
                            rustred::algebra::reconstruct::poly::horner(&field, numerator, &d);
                        Ok((
                            powers.clone(),
                            field.from_element(&field.mul(&above, &field.inv(&below))),
                        ))
                    })
                    .collect::<Result<Demand, String>>()
            })
            .collect()
    };
    let n = args.orders;
    // The series of every term's coefficient in t = d - d0.
    let d0 = element(args.d0);
    let mut series_terms: Vec<Vec<(Vec<i16>, Vec<Zp>)>> = Vec::new();
    for list in &terms {
        let mut own = Vec::new();
        for (powers, numerator, denominator) in list {
            let series = series_quotient(
                &field,
                &taylor_shift(&field, numerator, &d0),
                &taylor_shift(&field, denominator, &d0),
                n,
            )
            .ok_or("the denominator of a coefficient vanishes at d0")?;
            own.push((powers.clone(), series));
        }
        series_terms.push(own);
    }
    // Right-hand side m * n + k: order k of demand m.
    let series_demands = |perturb: bool| -> Vec<Demand> {
        let mut out = Vec::with_capacity(series_terms.len() * n);
        for (m, list) in series_terms.iter().enumerate() {
            for k in 0..n {
                let mut demand: Demand = Vec::with_capacity(list.len());
                for (index, (powers, series)) in list.iter().enumerate() {
                    let mut value = series[k];
                    if perturb && m == 0 && index == 0 && k == 1.min(n - 1) {
                        field.add_assign(&mut value, &field.one());
                    }
                    if !field.is_zero(&value) {
                        demand.push((powers.clone(), field.from_element(&value)));
                    }
                }
                out.push(demand);
            }
        }
        out
    };

    let cache_options = SweepCacheOptions {
        structures: args.structures.clone(),
        more_structures: Vec::new(),
        fields: args.fields.clone(),
        keep_fields: args.keep_fields,
    };
    let mut cache = SweepCache::new(&family, cache_options).map_err(|e| e.to_string())?;
    if let Some(gib) = args.field_cache_gib {
        cache = cache.with_encoded_field_bytes((gib * (1u64 << 30) as f64) as usize);
    }
    let cache = Arc::new(cache);
    let base_options = SweepOptions {
        top: spec.top.clone(),
        cut: args.cut.clone(),
        rules: BoxRules::measured(),
        workers: args.workers,
        cache: Some(cache.clone()),
        certificate: None,
        seed: spec.seed,
        learn: true,
        prefetch_fields: args.prefetch,
        ..SweepOptions::default()
    };
    let point0 = SweepPoint::new(&family, p, &[("d", args.d0)]).map_err(|e| e.to_string())?;
    let point1 = SweepPoint::new(&family, p, &[("d", args.d1)]).map_err(|e| e.to_string())?;
    let mut steps: Vec<Step> = Vec::new();

    // 1. Learn at d0, then 2. one replayed value at d0.
    let demand0 = value_at(args.d0)?;
    let learn = timed(&mut steps, "learn_d0", || {
        sweep(&family, &point0, &demand0, &base_options)
    })
    .map_err(|e| format!("learn at d0: {e}"))?;
    let learn_digest = terminal_digest(&learn);
    eprintln!(
        "[series] learn_d0 terminals digest {learn_digest}; cache {:?}",
        cache.statistics()
    );
    if args.learn_only {
        let report = serde_json::json!({
            "schema": "tangent-sweep-series.learn.v1",
            "spec": args.spec, "group": args.group, "cut": args.cut,
            "workers": args.workers, "keep_fields": args.keep_fields,
            "prefetch": args.prefetch, "field_cache_gib": args.field_cache_gib,
            "prime": p, "d0": args.d0, "right_hand_sides": learn.terminals.len(),
            "learn_terminals_digest": learn_digest,
            "learn_sectors": learn.sectors.len(),
            "cache": cache_json(&cache),
            "steps": steps.iter().map(|s| serde_json::json!({"name": s.name, "wall_seconds": s.wall,
                "cpu_seconds": s.cpu, "peak_rss_gib": s.peak_kib as f64 / 1048576.0})).collect::<Vec<_>>(),
            "learn": value_totals(&learn),
        });
        std::fs::write(
            args.out.join("report.json"),
            serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        return Ok(true);
    }
    let mut replay_options = base_options.clone();
    replay_options.learn = false;
    let base0 = timed(&mut steps, "base_d0_replay", || {
        sweep(&family, &point0, &demand0, &replay_options)
    })
    .map_err(|e| format!("replay at d0: {e}"))?;
    // 3. The series at d0, replaying, once per chunk setting.
    let series_options = |chunk: Option<usize>| {
        let mut options = replay_options.clone();
        options.series = Some(SeriesOptions {
            orders: n,
            push_block_width: args.push_block_width,
            chunk_orders: chunk,
        });
        options
    };
    let demands = series_demands(false);
    let mut runs: Vec<(Option<usize>, SweepResult)> = Vec::new();
    for &chunk in &args.chunks {
        let name = match chunk {
            None => "series_d0".to_string(),
            Some(k) => format!("series_d0_k{k}"),
        };
        let options = series_options(chunk);
        let result = timed(&mut steps, &name, || {
            sweep(&family, &point0, &demands, &options)
        })
        .map_err(|e| format!("{name}: {e}"))?;
        runs.push((chunk, result));
    }
    drop(demands);
    let series = &runs[0].1;
    let identical: Vec<serde_json::Value> = runs[1..]
        .iter()
        .map(|(chunk, result)| {
            let differ = (0..series.terminals.len())
                .filter(|&index| result.terminals.get(index) != series.terminals.get(index))
                .count();
            serde_json::json!({"chunk_orders": chunk, "right_hand_sides": series.terminals.len(),
                "differing_right_hand_sides": differ,
                "terminal_entries": result.terminals.iter().map(|t| t.len()).sum::<usize>()})
        })
        .collect();
    let all_identical = identical
        .iter()
        .all(|entry| entry["differing_right_hand_sides"] == 0);
    // 4. Base at d1, replaying.
    let demand1 = value_at(args.d1)?;
    let base = if args.skip_base {
        None
    } else {
        Some(
            timed(&mut steps, "base_d1", || {
                sweep(&family, &point1, &demand1, &replay_options)
            })
            .map_err(|e| format!("base at d1: {e}"))?,
        )
    };

    // 5. Gate.
    let sums_count = terms.len();
    let t1 = field.sub(&element(args.d1), &d0);
    let at_d1 = |m: usize, key: &Vec<i16>| -> Option<Zp> {
        base.as_ref()
            .map(|base| element(base.terminals[m].get(key).copied().unwrap_or(0)))
    };
    let mut gate = 0usize;
    let mut mismatches = 0usize;
    let mut insufficient = 0usize;
    let mut order0_mismatches = 0usize;
    let mut control_detected = 0usize;
    let mut control_eligible = 0usize;
    let mut max_needed = 0usize;
    let mut low_surplus = 0usize;
    let mut tsv = String::from(
        "sum\tlines\tpowers\tnum_deg\tden_deg\tneeded\tsurplus\tmatch_d1\tcontrol_detects\n",
    );
    let mut by_lines: BTreeMap<usize, (usize, usize, usize)> = BTreeMap::new();
    let mut population = 0usize;
    for m in 0..sums_count {
        let mut keys: BTreeMap<Vec<i16>, ()> = BTreeMap::new();
        for k in 0..n {
            keys.extend(
                series.terminals[m * n + k]
                    .keys()
                    .map(|key| (key.clone(), ())),
            );
        }
        if let Some(base) = &base {
            keys.extend(base.terminals[m].keys().map(|key| (key.clone(), ())));
        }
        keys.extend(learn.terminals[m].keys().map(|key| (key.clone(), ())));
        population += keys.len();
        // Order 0 against the learn at d0: every terminal.
        for key in keys.keys() {
            let order0 = series.terminals[m * n].get(key).copied().unwrap_or(0);
            if order0 != learn.terminals[m].get(key).copied().unwrap_or(0) {
                order0_mismatches += 1;
            }
        }
        for key in select_keys(keys.into_keys().collect(), &spec.top, args.gate_sample) {
            gate += 1;
            let s: Vec<Zp> = (0..n)
                .map(|k| element(series.terminals[m * n + k].get(&key).copied().unwrap_or(0)))
                .collect();
            let lines = spec.top.iter().filter(|&&l| key[l] > 0).count();
            let (found, value) = reconstructed(&field, &s, &t1).ok_or("no Pade approximant")?;
            let (nd, dd) = found.degrees();
            let needed = found.orders_used();
            max_needed = max_needed.max(needed);
            if found.surplus < 2 {
                low_surplus += 1;
            }
            let matched = at_d1(m, &key).is_none_or(|want| want == value);
            if !matched {
                mismatches += 1;
                if found.surplus < 1 {
                    insufficient += 1;
                }
            }
            // Control (a): one order fewer than the approximant uses.
            let mut detects = "-";
            if let Some(want) = at_d1(m, &key)
                && needed >= 2
                && needed <= n
            {
                control_eligible += 1;
                let wrong = reconstructed(&field, &s[..needed - 1], &t1)
                    .is_none_or(|(_, value)| value != want);
                if wrong {
                    control_detected += 1;
                }
                detects = if wrong { "yes" } else { "NO" };
            }
            let entry = by_lines.entry(lines).or_insert((0, 0, 0));
            entry.0 += 1;
            entry.1 = entry.1.max(needed);
            entry.2 += usize::from(!matched);
            tsv += &format!(
                "{m}\t{lines}\t{key:?}\t{nd}\t{dd}\t{needed}\t{}\t{matched}\t{detects}\n",
                found.surplus
            );
        }
    }
    std::fs::write(args.out.join("terminals.tsv"), tsv).map_err(|e| e.to_string())?;
    let replay0_equal = (0..sums_count).all(|m| base0.terminals[m] == learn.terminals[m]);

    // 6. Control (b): a perturbed input.
    let mut perturbed = serde_json::Value::Null;
    let mut perturbed_detected = true;
    if args.perturb && base.is_some() {
        let demands = series_demands(true);
        let options = series_options(args.chunks[0]);
        let altered = timed(&mut steps, "series_d0_perturbed", || {
            sweep(&family, &point0, &demands, &options)
        })
        .map_err(|e| format!("perturbed series: {e}"))?;
        let mut differ = 0usize;
        let mut count = 0usize;
        for m in 0..sums_count {
            let mut keys: BTreeMap<Vec<i16>, ()> = BTreeMap::new();
            if let Some(base) = &base {
                keys.extend(base.terminals[m].keys().map(|key| (key.clone(), ())));
            }
            for k in 0..n {
                keys.extend(
                    altered.terminals[m * n + k]
                        .keys()
                        .map(|key| (key.clone(), ())),
                );
            }
            for key in select_keys(keys.into_keys().collect(), &spec.top, args.gate_sample) {
                count += 1;
                let s: Vec<Zp> = (0..n)
                    .map(|k| element(altered.terminals[m * n + k].get(&key).copied().unwrap_or(0)))
                    .collect();
                let value = reconstructed(&field, &s, &t1).map(|(_, value)| value);
                if value != at_d1(m, &key) {
                    differ += 1;
                }
            }
        }
        perturbed_detected = differ > 0;
        perturbed = serde_json::json!({"terminals": count, "mismatches_at_d1": differ,
            "change": "order 1 of the first demand term + 1", "detected": perturbed_detected});
    }

    let gate_ok = mismatches == 0 && order0_mismatches == 0 && replay0_equal;
    // Gate P3: a control that does not see its change fails the run.
    let controls_ok = control_detected == control_eligible && perturbed_detected;
    let verdict = if base.is_none() {
        "no-base"
    } else if gate_ok {
        "EXACT"
    } else if mismatches == insufficient && order0_mismatches == 0 && replay0_equal {
        "INSUFFICIENT_ORDERS"
    } else {
        "MISMATCH"
    };
    let report = serde_json::json!({
        "schema": "tangent-sweep-series.report.v1",
        "spec": args.spec, "group": args.group, "cut": args.cut, "orders": n,
        "push_block_width": args.push_block_width, "chunk_orders": args.chunks,
        "workers": args.workers, "keep_fields": args.keep_fields, "individual": args.individual,
        "structures": args.structures, "prime": p, "d0": args.d0, "d1": args.d1,
        "demand_terms_total": total, "demand_terms_kept": kept, "right_hand_sides": sums_count,
        "steps": steps.iter().map(|s| serde_json::json!({"name": s.name, "wall_seconds": s.wall,
            "cpu_seconds": s.cpu, "peak_rss_gib": s.peak_kib as f64 / 1048576.0})).collect::<Vec<_>>(),
        "chunked_runs_identical_to_first": all_identical,
        "chunked_runs": identical,
        "gate": {
            "terminals": gate, "terminal_population": population,
            "gate_sample_per_line_count": (args.gate_sample != usize::MAX).then_some(args.gate_sample),
            "mismatches_at_d1": mismatches, "mismatches_with_surplus_below_1": insufficient,
            "order0_mismatches_vs_learn_d0": order0_mismatches,
            "base_replay_d0_equals_learn_d0": replay0_equal, "max_orders_needed": max_needed,
            "terminals_with_surplus_below_2": low_surplus,
            "by_lines": by_lines.iter().map(|(l, (c, need, mis))| serde_json::json!({"lines": l,
                "terminals": c, "max_needed": need, "mismatches": mis})).collect::<Vec<_>>(),
            "control_one_order_short": {"eligible": control_eligible, "detected": control_detected},
            "control_perturbed_input": perturbed,
            "controls_ok": controls_ok,
            "verdict": verdict,
        },
        "series": runs.iter().map(|(chunk, result)| serde_json::json!({"chunk_orders": chunk,
            "totals": series_totals(result)})).collect::<Vec<_>>(),
        "series_sectors": series.sectors.iter().map(|s| serde_json::json!({
            "lines": s.lines.len(), "mask_lines": s.lines, "rank": s.rank, "columns": s.columns,
            "solve_seconds": s.solve_seconds, "reduce_seconds": s.reduce_seconds,
            "series": s.series})).collect::<Vec<_>>(),
        "learn": value_totals(&learn),
        "learn_terminals_digest": learn_digest,
        "prefetch": args.prefetch, "field_cache_gib": args.field_cache_gib,
        "cache": cache_json(&cache),
        "base_d0_replay": value_totals(&base0),
        "base_d1": base.as_ref().map(value_totals),
    });
    std::fs::write(
        args.out.join("report.json"),
        serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    eprintln!(
        "[series] gate {verdict}: terminals {gate} mismatches {mismatches} (surplus<1: {insufficient}) order0 {order0_mismatches} replay0 {replay0_equal} max_needed {max_needed} control {control_detected}/{control_eligible} perturbed detected {perturbed_detected}; chunked runs identical: {all_identical}"
    );
    Ok(gate_ok && all_identical && controls_ok)
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => {
            eprintln!("[series] CHECK FAILED");
            ExitCode::from(1)
        }
        Err(message) => {
            eprintln!("[series] error: {message}");
            ExitCode::from(2)
        }
    }
}
