//! One dumped vakint p request as one command (forward-pass measurements).
//!
//! ```text
//! p_request_run <package dir> <request.json> <threads>
//! ```
//!
//! `<request.json>` is a `vakint.p-request.v1` file written by vakint with
//! `VAKINT_DUMP_ORDERED_REQUEST=<dir>`: the exact inputs (presentation,
//! powers, canonical coefficient) of one RustRed p request. The request is
//! reduced as vakint sends it: vakint's route switches (orbit routes off
//! unless `RUSTRED_P_ORBIT_ROUTES` is set, `RUSTRED_P_ROUTE_STAGED=1` unless
//! set), the arithmetic of its loop count (`modular_polynomial` up to four
//! loops, `modular_sampled` at five; `P_REQ_ARITH=polynomial|sampled|exact`
//! overrides) on `<threads>` threads, the Ordered scheduler on `<threads>`
//! threads, onto the masters, uncovered keys refused. No step cache unless
//! `P_REQ_STEP_CACHE=1` (one in memory, as vakint keeps per library).
//! `P_REQ_REPEAT=n` reduces the same request `n` times in the process.
//!
//! Prints one JSON line per reduction on stdout: reduce wall and process CPU
//! seconds, peak RSS, the counters of the request and a BLAKE3 digest of the
//! exact terms and conditions. Diagnostics of the run come from RustRed's own
//! switches (`RUSTRED_PAR_STATS`, `RUSTRED_ORDERED_MODULAR_STATS` with the
//! trace digest). With the `fwd-profile` feature, `RUSTRED_FWD_PROFILE=1|2`
//! writes the phase timer's report to `P_REQ_PROFILE=<file>`.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::path::PathBuf;
use std::time::Instant;

use rustred::algebra::Coefficient;
use rustred::family::IntegralKey;
use rustred::propagator::PresentationId;
use rustred::propagator::library::{PReductionRequest, PUncoveredPolicy};
use rustred::reduction::{
    ModularCommon, OrderedSchedulerOptions, OrderedWeightArithmetic, PolynomialOptions,
    ReductionLimits, SampledOptions,
};
use rustred_app::propagator::{PLibraryOptions, PLibrarySource, load_p_library};
use serde::Deserialize;
use serde_json::json;
use symbolica::atom::AtomCore;
use symbolica::domains::integer::Z;
use symbolica::domains::rational::Q;

#[derive(Deserialize)]
struct Request {
    loop_count: usize,
    #[serde(default)]
    input_digest: String,
    #[serde(default)]
    ordered_weight_arithmetic: String,
    inputs: Vec<Input>,
}

#[derive(Deserialize)]
struct Input {
    presentation: u32,
    powers: Vec<i64>,
    coefficient: String,
}

fn status_gb(field: &str) -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find(|line| line.starts_with(field))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|kb| kb.parse::<f64>().ok())
        .unwrap_or(0.0)
        / 1048576.0
}

fn process_cpu_seconds() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .map_or(vec![], |(_, rest)| rest.split_whitespace().collect());
    let ticks = |i: usize| {
        fields
            .get(i)
            .and_then(|x| x.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    (ticks(11) + ticks(12)) / 100.0
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: p_request_run <package dir> <request.json> <threads>");
        std::process::exit(2);
    }
    let threads: usize = args[3].parse().expect("threads");
    // vakint's route switches (vakint p_route.rs): staged transport unless set.
    if std::env::var_os("RUSTRED_P_ROUTE_STAGED").is_none_or(|v| v.is_empty()) {
        // SAFETY: before any other thread exists.
        unsafe { std::env::set_var("RUSTRED_P_ROUTE_STAGED", "1") };
    }
    let orbit_routes = std::env::var("RUSTRED_P_ORBIT_ROUTES")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .is_some_and(|v| !matches!(v.as_str(), "0" | "off" | "no" | "false"));

    let started = Instant::now();
    let library = match load_p_library(
        PLibrarySource::Directory(PathBuf::from(&args[1])),
        &PLibraryOptions {
            verify_descent: false,
        },
    ) {
        Ok(library) => library,
        Err(error) => {
            eprintln!("error: the package {} was refused at load: {error}", args[1]);
            std::process::exit(6);
        }
    };
    library.set_route_canonicalization(orbit_routes);
    let load_seconds = started.elapsed().as_secs_f64();

    let started = Instant::now();
    let text = std::fs::read(&args[2]).expect("request file");
    let request: Request = serde_json::from_slice(&text).expect("a vakint.p-request.v1 document");
    drop(text);
    let context = library.coefficient_context();
    let variables = context.one().numerator.get_vars();
    let parse = |input: &Input| -> (PresentationId, IntegralKey, Coefficient) {
        let atom = symbolica::try_parse!(&input.coefficient, default_namespace = "rustred")
            .unwrap_or_else(|e| panic!("coefficient {:?}: {e}", input.coefficient));
        let coefficient: Coefficient = atom
            .as_view()
            .try_to_rational_polynomial(&Q, &Z, Some(variables.clone()))
            .unwrap_or_else(|e| panic!("coefficient {:?}: {e:?}", input.coefficient));
        assert!(context.contains(&coefficient), "coefficient outside the library context");
        (
            PresentationId(input.presentation),
            IntegralKey::try_new(input.powers.clone()).expect("a key"),
            coefficient,
        )
    };
    let chunk = request.inputs.len().div_ceil(16).max(1);
    let inputs: Vec<(PresentationId, IntegralKey, Coefficient)> = std::thread::scope(|scope| {
        let handles: Vec<_> = request
            .inputs
            .chunks(chunk)
            .map(|part| scope.spawn(move || part.iter().map(parse).collect::<Vec<_>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("parser thread"))
            .collect()
    });
    let parse_seconds = started.elapsed().as_secs_f64();
    let loops = request.loop_count;
    let input_terms = inputs.len();
    drop(request.inputs);

    let common = ModularCommon {
        threads,
        ..Default::default()
    };
    let arithmetic = match std::env::var("P_REQ_ARITH").ok().as_deref() {
        Some("exact") => OrderedWeightArithmetic::Exact,
        Some("sampled") => {
            OrderedWeightArithmetic::ModularSampled(common, SampledOptions::default())
        }
        Some("polynomial") => {
            OrderedWeightArithmetic::ModularPolynomial(common, PolynomialOptions::default())
        }
        _ if loops == 5 => {
            OrderedWeightArithmetic::ModularSampled(common, SampledOptions::default())
        }
        _ => OrderedWeightArithmetic::ModularPolynomial(common, PolynomialOptions::default()),
    };
    let step_cache = (std::env::var("P_REQ_STEP_CACHE").as_deref() == Ok("1")).then(|| {
        rustred::reduction::OrderedStepCache::in_memory(
            library.step_cache_binding().expect("a step cache binding"),
            Default::default(),
        )
    });
    let repeat: usize = std::env::var("P_REQ_REPEAT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    eprintln!(
        "p_request_run: {input_terms} inputs, {loops} loops, load {load_seconds:.1} s, parse {parse_seconds:.1} s, \
         rss {:.2} GB; {arithmetic:?} on {threads} threads (vakint's dump: {})",
        status_gb("VmRSS:"),
        request.ordered_weight_arithmetic
    );

    #[cfg(feature = "fwd-profile")]
    let fwd_profile: Option<u8> = std::env::var("RUSTRED_FWD_PROFILE")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&v| v > 0);

    for run in 0..repeat {
        #[cfg(feature = "fwd-profile")]
        if let Some(level) = fwd_profile {
            rustred::prof::start(level);
            rustred::prof::reset();
        }
        let cpu = process_cpu_seconds();
        let started = Instant::now();
        #[cfg(feature = "fwd-profile")]
        let root = rustred::prof::Scope::enter(rustred::prof::Cat::Root);
        let result = library.reduce(PReductionRequest {
            inputs: inputs.clone(),
            arithmetic,
            scheduler: OrderedSchedulerOptions::with_threads(threads),
            step_cache: step_cache.clone(),
            uncovered: PUncoveredPolicy::Reject,
            onto_masters: true,
            limits: ReductionLimits::default(),
            inspector: None,
        });
        #[cfg(feature = "fwd-profile")]
        drop(root);
        let seconds = started.elapsed().as_secs_f64();
        let cpu = process_cpu_seconds() - cpu;
        #[cfg(feature = "fwd-profile")]
        if fwd_profile.is_some() {
            let mut report = rustred::prof::report();
            report["reduce_seconds"] = seconds.into();
            report["reduce_cpu_seconds"] = cpu.into();
            report["threads"] = threads.into();
            if let Ok(path) = std::env::var("P_REQ_PROFILE") {
                let path = if repeat > 1 {
                    format!("{path}.{run}")
                } else {
                    path
                };
                std::fs::write(path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
            }
            rustred::prof::stop();
        }
        let line = match &result {
            Ok(reduction) => {
                let mut hasher = blake3::Hasher::new();
                for term in &reduction.terms {
                    hasher.update(format!("{term:?}\n").as_bytes());
                }
                hasher.update(b"--conditions--\n");
                for condition in &reduction.nonzero_conditions {
                    hasher.update(format!("{condition:?}\n").as_bytes());
                }
                let progress = &reduction.statistics.progress;
                json!({
                    "run": run,
                    "request": args[2],
                    "input_digest": request.input_digest,
                    "input_terms": input_terms,
                    "loops": loops,
                    "threads": threads,
                    "reduce_seconds": seconds,
                    "reduce_cpu_seconds": cpu,
                    "peak_rss_gb": status_gb("VmHWM:"),
                    "terms": reduction.terms.len(),
                    "terms_blake3": hasher.finalize().to_hex().to_string(),
                    "rule_applications": reduction.statistics.work.rule_applications(),
                    "processed_keys": progress.processed_keys,
                    "emitted_terms": progress.emitted_terms,
                    "merged_terms": progress.merged_terms,
                    "cancelled_terms": progress.cancelled_terms,
                    "peak_frontier_keys": progress.peak_frontier_keys,
                    "terminal_keys": progress.terminal_keys,
                    "work": format!("{:?}", reduction.statistics.work),
                })
            }
            Err(error) => json!({
                "run": run,
                "request": args[2],
                "threads": threads,
                "reduce_seconds": seconds,
                "error": error.to_string(),
            }),
        };
        println!("{line}");
    }
}
