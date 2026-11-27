//! p5l-library: the first scope 1-5 p library from imported 5L tables, and its
//! acceptance checks.
//!
//! Exit 6 (every subcommand that loads a package): the package was refused at load; the reason is on stderr.
//!
//! ```text
//! p5l_library coverage <families.json> <max_loops>
//!     TSV per top of <max_loops> loops: the DAG nodes with a Custom action in its descent.
//! p5l_library assemble <families.json> <max_loops> <provided package dir> <imports.tsv> <out dir> <threads>
//!     assemble with CustomPayloads::Imported (provided payloads by class label from the package,
//!     imported nodes by graph key from p-import-table records), write the package (no basis layer).
//!     imports.tsv: <TID> \t <record .json> \t <payload .rrbin>, or (vk5l WP6) <TID> \t OPEN \t <graph key hex> \t
//!     <status> for a node declared not closed.  P5L_VERIFY=0 skips the descent certificate.
//!     RUSTRED_P_ASSEMBLE_CENSUS_SEED=<package dir> starts the census from an earlier package's (vk5l WP6).
//! p5l_library load <package dir> <verify 0|1>
//!     load time and peak RSS.
//! p5l_library encoding <sample> <payload .rrbin>...
//!     per payload: read, structure and decode time, decode RSS, coefficient terms, and the digits of an
//!     expanded vs a factored coefficient encoding on a sample (session 2).
//! p5l_library reduce <package dir> p<presentation>:<powers,...> ...
//!     vk5l WP1: the reproduction line of a typed refusal (OutsideBox, OutsideCertifiedSet, NodeNotClosed):
//!     the inputs at weight one reduced onto the terminals (Exact arithmetic, one thread); prints the terms, or the
//!     error and exits 3. P_RETAIN=1 uses PUncoveredPolicy::Retain.
//! p5l_library reduce-file <package dir> <inputs.tsv> <exact|modular> <threads>
//!     needs-compose: ONE request = the weighted sum of the file's inputs, one per line
//!     `p<presentation>:<powers,...> TAB <numerator> TAB <denominator>` (polynomials in d as space-separated
//!     `power:integer` monomials, integers of any size; empty = 1). Prints the terms like `reduce` (P_RETAIN=1 as there).
//! p5l_library reduce-files <package dir> <list.tsv> <exact|modular> <threads>
//!     needs-compose: one process, the package loaded once, the list's chunks `<inputs.tsv> TAB <output.txt>` reduced in order
//!     (each one request, as reduce-file), one shared step cache (P_STEP_CACHE=<dir>: opened, populated and saved after each
//!     chunk; unset = in memory). A chunk's output is written when it finishes (`.tmp` then renamed); a refusal is written as
//!     `error: ...` into its output and the loop continues. Chunks whose output exists are skipped (restartable).
//!     A storage stop (low-disk pause, failed checkpoint / trace / dictionary spill write or sync, refused resume) is
//!     not a refusal: the chunk's output is NOT written (it stays retryable) and the process exits 3.
//! p5l_library check <package dir> <top name> <dots> <rank> <ibp seeds> <laporta dots> <laporta rank>
//!     the cell numerator of the benchmark grid (rank r = dot(k1,p) dot(k2,p) dot(k1,k3) ...) times the top at
//!     powers 1 (first line 1 + dots): (A) the library reduction; (B) its top-sector part against a RustRed
//!     Laporta of the top sector modulo subsectors (RustRed's ordinary IBP rows, Z_p, p = 2^61-1, at three
//!     numeric d), mapped onto the library terminals by reducing the Laporta right-hand side integrals through
//!     the library; (C) random combinations of the top family's IBP rows at <ibp seeds> seeds reduce to zero
//!     exactly (modular_polynomial = exact in Q(d) by reconstruction).
//! p5l_library direct <package dir> <top name> (--keys 'K;..' | --keys-file F | --targets-box D,R)... [--d D] [--prime P]
//!     [--d2 D2 [--prime2 P2]] [--serve none|closed|all] [--symmetry none|top|all] [--masters 'K;..'] [--excess E]
//!     [--max-level L] [--seeds box|staircase] [--plan-out PLAN.jsonl] [--out OUT.json] [--threads T] [--verbose] [--no-compare]
//!     solve-core: the direct solver (rustred::direct) on the top presentation of <top name>, keys in that presentation's
//!     slots, at d = D (integer or n/m) modulo P (default the probe point d0, 2^61-1). --serve: sectors whose integrals
//!     are served by this library at the same point instead of seeds (closed = every owner lane but custom and scheme).
//!     ORACLE (default on): every target is also reduced by the library (exact, evaluated at the point) and compared
//!     with the solver's answer, each solver master mapped through the library. --d2: the plan replayed at a second
//!     point, a fresh solve there, both compared with each other and with the library. Exit 1 on any difference.
//! ```
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc; // as the rustred binary (mimalloc, also the C allocator)

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rustred::algebra::{Coefficient, CoefficientContext, ExactAlgebraLimits, IndexedAlgebraLimits};
use rustred::family::IntegralKey;
use rustred::identity::{ParametricIbpGenerator, ParametricRelation};
use rustred::propagator::PresentationId;
use rustred::propagator::census::PSectorFate;
use rustred::propagator::families::load_p_families;
use rustred::propagator::library::{
    CustomOwnerMeta, PBasis, PLibrary, PReduction, PReductionRequest, PTerminal, PUncoveredPolicy,
};
use rustred::propagator::payload_cache::PPayloadFile;
use rustred::propagator::present::top_topology;
use rustred::propagator::presentation::{Presentation, PresentationKind, Slot, SlotIsp, SlotLine};
use rustred::propagator::programs::CustomPayloadRef;
use rustred::propagator::topology::Action;
use rustred::propagator::topology::{ChildMode, Normalised, TopologyService, canonical, normalise};
use rustred::reduction::{
    ModularCommon, OrderedSchedulerOptions, OrderedWeightArithmetic, PolynomialOptions,
    ReductionLimits,
};
use rustred_app::propagator::assemble::SplitMix;
use rustred_app::propagator::loader::read_custom_payloads;
use rustred_app::propagator::{
    AssembleOptions, CustomPayloads, ImportedCustomNode, PLibraryOptions, PLibrarySource,
    assemble_library, load_p_library, write_p_library,
};
use serde_json::{Value, json};

type Input = (PresentationId, IntegralKey, Coefficient);

const P: u64 = (1 << 61) - 1;

fn rss() -> (f64, f64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find(|line| line.starts_with(name))
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<f64>().ok())
            .unwrap_or(0.0)
            / 1048576.0
    };
    (field("VmRSS:"), field("VmHWM:"))
}

fn stamp() -> String {
    let (now, peak) = rss();
    format!("[rss {now:.2} GB, peak {peak:.2} GB]")
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("coverage") => coverage(&args[2], args[3].parse().unwrap()),
        Some("assemble") => assemble(&args[2..]),
        Some("load") => {
            load(&args[2], args[3] == "1");
        }
        Some("check") => check(&args[2..]),
        Some("direct") => direct_cli(&args[2..]),
        Some("reduce") => reduce_cli(&args[2..]),
        Some("reduce-file") => reduce_file_cli(&args[2..]),
        Some("reduce-files") => reduce_files_cli(&args[2..]),
        // gate R-B1: p5l_library orbit-digest <package dir> <node>: the value of
        // library.json orbit_required_digests[<node>] for the package's
        // orbits.rrbin (and whether each presentation of the node has a
        // nontrivial group there)
        Some("orbit-digest") => {
            let dir = std::path::Path::new(&args[2]);
            let node = &args[3];
            let manifest: rustred_app::propagator::format::LibraryManifest =
                serde_json::from_slice(&std::fs::read(dir.join("library.json")).unwrap()).unwrap();
            let presentations: Vec<PresentationId> = manifest
                .presentations
                .iter()
                .filter(|p| {
                    std::path::Path::new(&p.family)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        == Some(node.as_str())
                })
                .map(|p| PresentationId(p.index))
                .collect();
            let saved = rustred::propagator::saved_orbits::PSavedOrbits::decode(
                &std::fs::read(dir.join("orbits.rrbin")).unwrap(),
            )
            .unwrap();
            for p in &presentations {
                eprintln!(
                    "presentation {} of {node}: nontrivial group {}",
                    p.0,
                    saved.has_nontrivial_group(*p)
                );
            }
            println!("{}", saved.node_group_digest(&presentations));
        }
        Some("encoding") => encoding(&args[2..]),
        // vk5l WP6: p5l_library seed-fingerprints <package dir> <out.json>
        Some("seed-fingerprints") => {
            let count = rustred_app::propagator::seed::write_seed_fingerprints(
                std::path::Path::new(&args[2]),
                std::path::Path::new(&args[3]),
            )
            .unwrap();
            println!("{count} family fingerprints written to {}", args[3]);
        }
        Some("edges") => edges(
            &args[2],
            args[3].parse().unwrap(),
            args.get(4).map(String::as_str),
        ),
        _ => panic!("usage: see the module documentation"),
    }
}

// ---------------------------------------------------------------------------
// coverage
// ---------------------------------------------------------------------------

fn coverage(families: &str, loops: u8) {
    let text = std::fs::read_to_string(families).unwrap();
    let (file, _) = load_p_families(&text).unwrap();
    let entries: Vec<_> = (file.families.iter())
        .filter(|entry| entry.loops <= loops)
        .cloned()
        .collect();
    let roots: Vec<_> = entries.iter().map(top_topology).collect();
    let started = Instant::now();
    let dag = TopologyService::new().reduction_graph(&roots, ChildMode::ForcerTree);
    eprintln!(
        "dag: {} nodes, {} edges, {:.1} s",
        dag.nodes.len(),
        dag.edges.len(),
        started.elapsed().as_secs_f64()
    );
    let index: HashMap<Vec<u8>, u32> = (dag.nodes.iter())
        .map(|node| (node.key.as_bytes().to_vec(), node.index))
        .collect();
    let mut out = std::io::stdout().lock();
    writeln!(out, "top\tloops\ttop_node\ttop_action\tnodes\tcustom_nodes").unwrap();
    for (entry, root) in entries.iter().zip(&roots) {
        if entry.loops != loops {
            continue;
        }
        let Normalised::Topo(topo, _) = normalise(root) else {
            writeln!(out, "{}\t{}\t-\tzero\t0\t", entry.name, entry.loops).unwrap();
            continue;
        };
        let (key, _) = canonical(&topo);
        let start = index[key.as_bytes()];
        let mut seen = BTreeSet::from([start]);
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            for &child in &dag.nodes[node as usize].children {
                if seen.insert(child) {
                    stack.push(child);
                }
            }
        }
        let custom: Vec<String> = (seen.iter())
            .filter(|&&node| matches!(dag.nodes[node as usize].action, Action::Custom))
            .map(|node| node.to_string())
            .collect();
        writeln!(
            out,
            "{}\t{}\t{}\t{:?}\t{}\t{}",
            entry.name,
            entry.loops,
            start,
            dag.nodes[start as usize].action.kind(),
            seen.len(),
            custom.join(",")
        )
        .unwrap();
    }
}

// ---------------------------------------------------------------------------
// assemble
// ---------------------------------------------------------------------------

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn ints(value: &Value) -> Vec<i64> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect()
}

/// The import presentation of a `p-import-table` record (`presentation_slots`).
fn record_presentation(record: &Value, context: &CoefficientContext) -> Presentation {
    let slots: Vec<Slot> = (record["presentation_slots"].as_array().unwrap().iter())
        .map(|slot| {
            if let Some(line) = slot.get("line") {
                Slot::Line(SlotLine {
                    momentum: ints(line),
                    eps_units: slot["eps_units"].as_u64().unwrap() as u8,
                })
            } else {
                let isp = slot["isp"].as_array().unwrap();
                Slot::Isp(SlotIsp {
                    left: ints(&isp[0]),
                    right: ints(&isp[1]),
                })
            }
        })
        .collect();
    assert_eq!(record["presentation_kind"], "caller");
    assert_eq!(record["external_square"], -1);
    Presentation::from_slots(
        PresentationId(0),
        PresentationKind::Caller,
        record["table_family"].as_str().unwrap(),
        record["loops"].as_u64().unwrap() as u8,
        slots,
        context,
        None,
    )
    .unwrap()
}

fn record_meta(record: &Value) -> CustomOwnerMeta {
    let mut charts: Vec<u64> = (record["charts"].as_array().unwrap().iter())
        .map(|chart| chart["chart"].as_u64().unwrap())
        .collect();
    charts.sort_unstable();
    CustomOwnerMeta {
        lp_count: record["lp_count"].as_u64().unwrap() as u32,
        residuals: record["residuals"].as_u64().unwrap() as u32,
        two_sided_axes: record["two_sided_axes"].as_u64().unwrap(),
        charts,
    }
}

fn assemble(args: &[String]) {
    let started = Instant::now();
    let families_text = std::fs::read_to_string(&args[0]).unwrap();
    let max_loops: u8 = args[1].parse().unwrap();
    let provided_dir = PathBuf::from(&args[2]);
    let imports = std::fs::read_to_string(&args[3]).unwrap();
    let out = PathBuf::from(&args[4]);
    let threads: usize = args[5].parse().unwrap();
    let verify = std::env::var("P5L_VERIFY").map_or(true, |v| v != "0");
    let (families, _) = load_p_families(&families_text).unwrap();
    let provided = read_custom_payloads(&PLibrarySource::Directory(provided_dir)).unwrap();
    eprintln!(
        "provided: {} payloads, {:.1} s {}",
        provided.len(),
        started.elapsed().as_secs_f64(),
        stamp()
    );
    let context = CoefficientContext::try_new(["d"]).unwrap();
    let mut imported = BTreeMap::new();
    let mut bytes_total = 0usize;
    let mut labels = BTreeMap::new();
    let mut open = BTreeMap::new();
    for line in imports
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
    {
        let fields: Vec<&str> = line.split('\t').collect();
        // vk5l WP6: `<TID> \t OPEN \t <graph key hex> \t <status>` declares the
        // node not closed (no payload; library.json `open_nodes`).
        if fields.get(1) == Some(&"OPEN") {
            let key = unhex(fields[2].trim());
            labels.insert(key.clone(), fields[0].to_owned());
            open.insert(
                key,
                (
                    fields[0].to_owned(),
                    fields.get(3).map_or("not closed", |s| s.trim()).to_owned(),
                ),
            );
            continue;
        }
        let record: Value =
            serde_json::from_str(&std::fs::read_to_string(fields[1]).unwrap()).unwrap();
        // Session 2: the payload stays on disk (read once by assembly for its
        // residuals, copied by the writer, built on use); P5L_EAGER=1 reads it here.
        let length = std::fs::metadata(fields[2]).unwrap().len();
        bytes_total += length as usize;
        let payload = if std::env::var("P5L_EAGER").is_ok_and(|v| v == "1") {
            CustomPayloadRef::Bytes(std::fs::read(fields[2]).unwrap().into())
        } else {
            CustomPayloadRef::File(Arc::new(PPayloadFile::new(
                PathBuf::from(fields[2]),
                length,
                None,
            )))
        };
        let key = unhex(record["graph_key"].as_str().unwrap());
        labels.insert(key.clone(), fields[0].to_owned());
        imported.insert(
            key,
            ImportedCustomNode {
                presentation: record_presentation(&record, &context),
                payload,
                meta: record_meta(&record),
            },
        );
    }
    eprintln!(
        "imported: {} nodes, {:.3} GB payload, {:.1} s {}",
        imported.len(),
        bytes_total as f64 / 1e9,
        started.elapsed().as_secs_f64(),
        stamp()
    );
    let t_assemble = Instant::now();
    let assembled = assemble_library(
        &families,
        max_loops,
        CustomPayloads::Imported {
            provided,
            imported,
            open,
        },
        &AssembleOptions {
            threads,
            verify_descent: verify,
        },
    );
    let assembled = match assembled {
        Ok(assembled) => assembled,
        Err(error) => {
            eprintln!(
                "ASSEMBLY FAILED after {:.1} s: {error}",
                t_assemble.elapsed().as_secs_f64()
            );
            std::process::exit(5);
        }
    };
    let assemble_seconds = t_assemble.elapsed().as_secs_f64();
    let library = &assembled.library;
    let mut lanes: BTreeMap<String, usize> = BTreeMap::new();
    for owner in library.owners() {
        *lanes.entry(format!("{:?}", owner.spec.lane)).or_default() += 1;
    }
    let callers = (library.presentations().iter())
        .filter(|p| matches!(p.kind, PresentationKind::Caller))
        .count();
    eprintln!(
        "assembled in {assemble_seconds:.1} s {}: {} presentations ({callers} imported), {} owners {lanes:?}, \
         {} terminals, census {} sectors / {} classes, timings {:?}, descent {:?}",
        stamp(),
        library.presentations().len(),
        library.owners().len(),
        library.terminals().len(),
        library.census().sectors.len(),
        library.census().classes.len(),
        assembled.timings,
        assembled
            .descent
            .as_ref()
            .map(|d| format!("{d:?}").chars().take(400).collect::<String>()),
    );
    // Which imported nodes became owners (a class owner is its min-GraphKey node).
    let mut used = Vec::new();
    for owner in library.owners() {
        let p = library.presentation(owner.spec.presentation);
        if let (PresentationKind::Caller, Some(node)) = (&p.kind, &p.node) {
            used.push(labels[&node.graph_key.to_vec()].clone());
        }
    }
    used.sort();
    let t_write = Instant::now();
    write_p_library(&assembled, &out).unwrap();
    let write_seconds = t_write.elapsed().as_secs_f64();
    let summary = json!({
        "max_loops": max_loops, "tops": assembled.families.families.iter().map(|f| f.name.clone()).collect::<Vec<_>>(),
        "presentations": library.presentations().len(), "imported_presentations": callers,
        "owners": library.owners().len(), "lanes": lanes, "terminals": library.terminals().len(),
        "census_sectors": library.census().sectors.len(), "classes": library.census().classes.len(),
        "dag_nodes": assembled.dag.nodes.len(), "imported_owners": used,
        "open_nodes": library.open_nodes().values().map(|o| o.node.clone()).collect::<Vec<_>>(),
        "assemble_seconds": assemble_seconds, "write_seconds": write_seconds,
        "timings": assembled.timings.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
        "verify_descent": verify, "peak_rss_gb": rss().1,
        "process_seconds": started.elapsed().as_secs_f64(),
    });
    println!("{}", serde_json::to_string_pretty(&summary).unwrap());
}

// ---------------------------------------------------------------------------
// load
// ---------------------------------------------------------------------------

/// `reduce <package dir> p<id>:<powers> ...` (vk5l WP1 reproduction line).
fn reduce_cli(args: &[String]) {
    let (library, _) = load(&args[0], false);
    let one = library.coefficient_context().one();
    let inputs: Vec<Input> = args[1..]
        .iter()
        .map(|spec| {
            let (id, powers) = spec
                .strip_prefix('p')
                .and_then(|rest| rest.split_once(':'))
                .unwrap_or_else(|| panic!("input {spec:?}: p<presentation>:<powers,...>"));
            let powers: Vec<i64> = powers
                .split(',')
                .map(|power| power.trim().parse().expect("an integer power"))
                .collect();
            (
                PresentationId(id.parse().expect("a presentation id")),
                IntegralKey::try_new(powers).expect("a key"),
                one.clone(),
            )
        })
        .collect();
    let uncovered = if std::env::var("P_RETAIN").as_deref() == Ok("1") {
        PUncoveredPolicy::Retain
    } else {
        PUncoveredPolicy::Reject
    };
    let result = library.reduce(PReductionRequest {
        inputs,
        arithmetic: OrderedWeightArithmetic::Exact,
        scheduler: OrderedSchedulerOptions::default(),
        step_cache: None,
        uncovered,
        onto_masters: false,
        limits: ReductionLimits::default(),
        inspector: None,
    });
    print_reduction(&library, result);
}

fn print_reduction(
    library: &PLibrary,
    result: Result<PReduction, rustred::propagator::error::PError>,
) {
    match result {
        Ok(reduction) => {
            // vk5l WP2: the recipe / relation-cache counters of this request
            let stats = reduction.relation_cache;
            let recipes = rustred::propagator::recipes::recipe_statistics();
            eprintln!(
                "p-reduce counters: outside_certified {} | outside_rule_steps {} outside_entry_hits {} outside_budget_hits {} \
                 outside_failures {} | relation_cache shipped_hits {} cache_hits {} misses {} inserts {} \
                 bytes_written {} | recipe solves {} outside_solves {} | bytes_on_disk {}",
                reduction.outside_certified.len(),
                recipes.outside_rule_steps,
                recipes.outside_entry_hits,
                recipes.outside_budget_hits,
                recipes.outside_failures,
                stats.shipped_hits,
                stats.cache_hits,
                stats.misses,
                stats.inserts,
                stats.bytes_written,
                recipes.solves,
                recipes.outside_solves,
                rustred::propagator::recipes::relation_cache_bytes_on_disk()
            );
            for term in &reduction.terms {
                let basis = match &term.basis {
                    PBasis::Residual(id) => match library.residual_terminal(*id) {
                        Ok(Some(named)) => format!(
                            "PResidual({}, {:?}){}",
                            named.node,
                            named.key.powers(),
                            if named.retained.is_some() {
                                " [retained]"
                            } else {
                                ""
                            }
                        ),
                        _ => format!("{:?}", term.basis),
                    },
                    other => format!("{other:?}"),
                };
                println!("{basis} {:?} : {}", term.tag, term.coefficient);
            }
        }
        Err(error) => {
            let recipes = rustred::propagator::recipes::recipe_statistics();
            let stats = rustred::propagator::relation_entries::relation_cache_statistics();
            eprintln!(
                "p-reduce counters (refused): outside_rule_steps {} outside_entry_hits {} outside_budget_hits {} \
                 outside_failures {} | relation_cache shipped_hits {} cache_hits {} inserts {} | recipe solves {} outside_solves {}",
                recipes.outside_rule_steps,
                recipes.outside_entry_hits,
                recipes.outside_budget_hits,
                recipes.outside_failures,
                stats.shipped_hits,
                stats.cache_hits,
                stats.inserts,
                recipes.solves,
                recipes.outside_solves
            );
            eprintln!("error: {error}");
            std::process::exit(3);
        }
    }
}

fn format_reduction(library: &PLibrary, reduction: &PReduction) -> String {
    let mut out = String::new();
    for term in &reduction.terms {
        let basis = match &term.basis {
            PBasis::Residual(id) => match library.residual_terminal(*id) {
                Ok(Some(named)) => format!(
                    "PResidual({}, {:?}){}",
                    named.node,
                    named.key.powers(),
                    if named.retained.is_some() {
                        " [retained]"
                    } else {
                        ""
                    }
                ),
                _ => format!("{:?}", term.basis),
            },
            other => format!("{other:?}"),
        };
        out.push_str(&format!("{basis} {:?} : {}\n", term.tag, term.coefficient));
    }
    out
}

/// 12d2: `text` durably at `output`: written to `<output>.tmp`, fsynced,
/// renamed, and the parent directory fsynced; the first failing step is
/// returned with its path.
fn durable_write(output: &str, text: &str) -> Result<(), String> {
    use std::io::Write;
    let tmp = format!("{output}.tmp");
    let mut file =
        std::fs::File::create(&tmp).map_err(|e| format!("creating {tmp} failed: {e}"))?;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("writing {tmp} failed: {e}"))?;
    file.sync_all()
        .map_err(|e| format!("fsync of {tmp} failed: {e}"))?;
    drop(file);
    std::fs::rename(&tmp, output).map_err(|e| format!("renaming {tmp} to {output} failed: {e}"))?;
    let parent = match std::path::Path::new(output).parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    let dir = std::fs::File::open(&parent)
        .map_err(|e| format!("opening directory {} failed: {e}", parent.display()))?;
    dir.sync_all().map_err(|e| {
        // the output is in place but not durable: withdraw it, so that a
        // re-launch (which skips existing outputs) replays and commits again
        let withdrawn = std::fs::remove_file(output).map_or_else(
            |r| format!("; removing {output} failed too: {r}"),
            |()| format!("; {output} withdrawn"),
        );
        format!(
            "fsync of directory {} failed: {e}{withdrawn}",
            parent.display()
        )
    })
}

fn reduce_files_cli(args: &[String]) {
    // 12d2: a resumable request keeps its final state and trace until its
    // output file is durably written (a failed write re-launches as a replay).
    rustred::reduction::set_resume_caller_commit(true);
    let (library, _) = load(&args[0], false);
    let pruning = target_keep_from_env();
    let context = library.coefficient_context();
    let threads: usize = args.get(3).map_or(1, |t| t.parse().expect("threads"));
    let mode = args.get(2).cloned().unwrap_or_default();
    let binding = library.step_cache_binding().expect("step cache binding");
    let options = rustred::reduction::OrderedStepCacheOptions {
        populate: true,
        max_resident_bytes: std::env::var("P_STEP_CACHE_MAX_GB")
            .ok()
            .map(|g| (g.parse::<f64>().unwrap() * 1e9) as usize),
        ..Default::default()
    };
    let cache = match std::env::var("P_STEP_CACHE") {
        Ok(dir) => rustred::reduction::OrderedStepCache::open(&dir, binding, options)
            .expect("open the step cache"),
        Err(_) => rustred::reduction::OrderedStepCache::in_memory(binding, options),
    };
    let list = std::fs::read_to_string(&args[1]).expect("list file");
    for line in list.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (input, output) = line.split_once('\t').expect("<inputs> TAB <output>");
        if std::path::Path::new(output).exists() {
            continue;
        }
        let started = Instant::now();
        let inputs = read_inputs(context, input);
        let n = inputs.len();
        let _ = rustred::reduction::take_resume_storage_stop();
        let arithmetic = match mode.as_str() {
            "modular" | "polynomial" => modular_polynomial(threads),
            "sampled" => modular_sampled(threads),
            _ => OrderedWeightArithmetic::Exact,
        };
        let result = library.reduce(PReductionRequest {
            inputs,
            arithmetic,
            scheduler: OrderedSchedulerOptions::default(),
            step_cache: if pruning {
                None
            } else {
                Some(Arc::clone(&cache))
            },
            uncovered: PUncoveredPolicy::Reject,
            onto_masters: false,
            limits: ReductionLimits::default(),
            inspector: None,
        });
        let text = match &result {
            Ok(reduction) => format_reduction(&library, reduction),
            Err(error) => {
                // R-B2: a storage stop is not this chunk's result: no output
                // (the chunk is re-run by the next launch), status 3
                if let Some(stop) = rustred::reduction::take_resume_storage_stop() {
                    eprintln!(
                        "reduce-files: chunk {input} stopped ({stop}): error: {error}; output {output} NOT written \
                         (retryable)"
                    );
                    std::process::exit(3);
                }
                format!("error: {error}\n")
            }
        };
        // 12d2: write, fsync, rename, fsync of the directory; on ANY failure the
        // resume files stay (no commit) and the process exits non-zero.
        if let Err(error) = durable_write(output, &text) {
            eprintln!("reduce-files: {error}; output NOT committed, resume state and trace kept");
            std::process::exit(5);
        }
        rustred::reduction::commit_resume();
        let saved = if std::env::var("P_STEP_CACHE").is_ok() {
            format!("{:?}", cache.save().map(|_| "saved"))
        } else {
            "mem".into()
        };
        let st = cache.statistics();
        eprintln!(
            "chunk {input}: {n} inputs, {} in {:.1} s {} pruned {} cache {saved} {st:?}",
            if result.is_ok() { "ok" } else { "ERROR" },
            started.elapsed().as_secs_f64(),
            stamp(),
            rustred::propagator::engine::target_pruned_count()
        );
    }
}

/// needs-compose: P_TARGET_KEEP=<file of owner class names, one per line> turns on target-master descent pruning
/// (rustred::propagator::engine::set_target_keep_classes); returns whether it is on.
fn target_keep_from_env() -> bool {
    let Ok(path) = std::env::var("P_TARGET_KEEP") else {
        return false;
    };
    let mut set = std::collections::HashSet::new();
    for line in std::fs::read_to_string(&path)
        .expect("P_TARGET_KEEP file")
        .lines()
    {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let hex = line.rsplit('-').next().unwrap();
        set.insert(u64::from_str_radix(hex, 16).expect("a class name ending in -<16 hex>"));
    }
    eprintln!(
        "target pruning ON: {} kept owner classes from {path}",
        set.len()
    );
    assert!(
        rustred::propagator::engine::set_target_keep_classes(set),
        "target set twice"
    );
    true
}

/// needs-compose: an exact integer (any size) as a coefficient, by base-10^9 chunks.
fn big_integer(context: &CoefficientContext, text: &str) -> Coefficient {
    let limits = exact();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    assert!(
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
        "integer {text:?}"
    );
    let base = context.integer(1_000_000_000);
    let mut value = context.zero();
    let head = digits.len() % 9;
    let mut chunks: Vec<&str> = Vec::new();
    if head > 0 {
        chunks.push(&digits[..head]);
    }
    let mut i = head;
    while i < digits.len() {
        chunks.push(&digits[i..i + 9]);
        i += 9;
    }
    for chunk in chunks {
        let part = context.integer(chunk.parse::<i64>().unwrap());
        value = context.try_mul(&value, &base, limits).unwrap();
        value = context.try_add(&value, &part, limits).unwrap();
    }
    if negative {
        context.try_neg(&value, limits).unwrap()
    } else {
        value
    }
}

/// needs-compose: `power:integer power:integer ...` -> polynomial in d (empty = 1).
fn poly_in_d(context: &CoefficientContext, text: &str) -> Coefficient {
    let limits = exact();
    let text = text.trim();
    if text.is_empty() {
        return context.one();
    }
    let d = context.parameter("d").expect("the library's parameter d");
    let mut value = context.zero();
    for mono in text.split_whitespace() {
        let (power, integer) = mono
            .split_once(':')
            .unwrap_or_else(|| panic!("monomial {mono:?}: power:integer"));
        let mut term = big_integer(context, integer);
        for _ in 0..power.parse::<u32>().expect("a power") {
            term = context.try_mul(&term, &d, limits).unwrap();
        }
        value = context.try_add(&value, &term, limits).unwrap();
    }
    value
}

fn read_inputs(context: &CoefficientContext, path: &str) -> Vec<Input> {
    let mut inputs: Vec<Input> = Vec::new();
    for line in std::fs::read_to_string(path).expect("inputs file").lines() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut cols = line.split('\t');
        let spec = cols.next().unwrap();
        let num = poly_in_d(context, cols.next().unwrap_or(""));
        let den = poly_in_d(context, cols.next().unwrap_or(""));
        let weight = context.try_div(&num, &den, exact()).unwrap();
        let (id, powers) = spec
            .strip_prefix('p')
            .and_then(|rest| rest.split_once(':'))
            .unwrap_or_else(|| panic!("input {spec:?}: p<presentation>:<powers,...>"));
        let powers: Vec<i64> = powers
            .split(',')
            .map(|p| p.trim().parse().expect("an integer power"))
            .collect();
        inputs.push((
            PresentationId(id.parse().expect("a presentation id")),
            IntegralKey::try_new(powers).expect("a key"),
            weight,
        ));
    }
    inputs
}

/// 12d2: the regular file behind stdout (`None` for a pipe, terminal, ...).
fn stdout_file() -> Option<std::path::PathBuf> {
    let path = std::fs::read_link("/proc/self/fd/1").ok()?;
    std::fs::metadata(&path).ok()?.is_file().then_some(path)
}

fn reduce_file_cli(args: &[String]) {
    // 12d2: the resume files stay until the result is printed to a regular
    // file and that file and its directory are fsynced; a resumable request
    // whose stdout is not a regular file (pipe, terminal) is refused up front:
    // its output could not be made durable (use reduce-files).
    rustred::reduction::set_resume_caller_commit(true);
    if std::env::var_os("RUSTRED_RESUME_DIR").is_some() && stdout_file().is_none() {
        eprintln!(
            "reduce-file: RUSTRED_RESUME_DIR is set but stdout is not a regular file: the output could not be made \
             durable before the resume files are released; redirect stdout to a file or use reduce-files"
        );
        std::process::exit(2);
    }
    let (library, _) = load(&args[0], false);
    let pruning = target_keep_from_env();
    let context = library.coefficient_context();
    let threads: usize = args.get(3).map_or(1, |t| t.parse().expect("threads"));
    let arithmetic = match args.get(2).map(String::as_str) {
        Some("modular" | "polynomial") => modular_polynomial(threads),
        Some("sampled") => modular_sampled(threads),
        _ => OrderedWeightArithmetic::Exact,
    };
    let started = Instant::now();
    let inputs = read_inputs(context, &args[1]);
    eprintln!(
        "reduce-file: {} inputs parsed in {:.2} s {}",
        inputs.len(),
        started.elapsed().as_secs_f64(),
        stamp()
    );
    let uncovered = if std::env::var("P_RETAIN").as_deref() == Ok("1") {
        PUncoveredPolicy::Retain
    } else {
        PUncoveredPolicy::Reject
    };
    let result = library.reduce(PReductionRequest {
        inputs,
        arithmetic,
        scheduler: OrderedSchedulerOptions::default(),
        step_cache: None,
        uncovered,
        onto_masters: false,
        limits: ReductionLimits::default(),
        inspector: None,
    });
    eprintln!(
        "reduce-file: reduced in {:.2} s {} (target pruning {pruning}: {} keys dropped)",
        started.elapsed().as_secs_f64(),
        stamp(),
        rustred::propagator::engine::target_pruned_count()
    );
    print_reduction(&library, result);
    {
        use std::io::Write;
        if let Err(e) = std::io::stdout().flush() {
            eprintln!("reduce-file: writing the result failed ({e}); resume state and trace kept");
            std::process::exit(4);
        }
    }
    if let Some(path) = stdout_file() {
        // fsync of the file behind fd 1 (same inode) and of its directory
        let file_sync = std::fs::File::open(&path).and_then(|f| f.sync_all());
        let dir = path
            .parent()
            .map_or_else(|| std::path::PathBuf::from("."), |p| p.to_path_buf());
        let dir_sync = std::fs::File::open(&dir).and_then(|d| d.sync_all());
        if let Err(e) = file_sync.and(dir_sync) {
            eprintln!(
                "reduce-file: fsync of the output {} or its directory failed ({e}); resume state and trace kept",
                path.display()
            );
            std::process::exit(5);
        }
    } else if std::env::var_os("RUSTRED_RESUME_DIR").is_some() {
        // checked at the start; stdout changed under us: keep the resume files
        eprintln!("reduce-file: stdout is no longer a regular file; resume state and trace kept");
        std::process::exit(5);
    }
    rustred::reduction::commit_resume();
}

fn load(dir: &str, verify: bool) -> (Arc<PLibrary>, f64) {
    let started = Instant::now();
    let library = match load_p_library(
        PLibrarySource::Directory(PathBuf::from(dir)),
        &PLibraryOptions {
            verify_descent: verify,
        },
    ) {
        Ok(library) => library,
        // A refused package (malformed, version mismatch, a required orbit
        // file absent or of another scope, ...) is an ordinary error, not a
        // crash: message on stderr, exit 6 (gate R-B FINAL 2, lane t266).
        Err(error) => {
            eprintln!("error: the package {dir} was refused at load: {error}");
            std::process::exit(6);
        }
    };
    let seconds = started.elapsed().as_secs_f64();
    eprintln!(
        "load {dir} verify {verify}: {seconds:.2} s {} ({} presentations, {} owners, {} terminals)",
        stamp(),
        library.presentations().len(),
        library.owners().len(),
        library.terminals().len()
    );
    println!(
        "{}",
        json!({"load_seconds": seconds, "verify": verify, "load_peak_rss_gb": rss().1,
               "presentations": library.presentations().len(), "owners": library.owners().len(),
               "program_budget": budget_json(&library)})
    );
    (library, seconds)
}

/// The program budget's counters (session 2), or null without a budget.
fn budget_json(library: &PLibrary) -> Value {
    library.program_budget().map_or(Value::Null, |budget| {
        let stats = budget.stats();
        json!({"limit_gb": stats.limit_bytes as f64 / 1e9,
               "resident_gb": stats.resident_bytes as f64 / 1e9,
               "peak_resident_gb": stats.peak_resident_bytes as f64 / 1e9,
               "builds": stats.builds, "rebuilds": stats.rebuilds, "evictions": stats.evictions,
               "build_seconds": stats.build_seconds_millis as f64 / 1e3})
    })
}

// ---------------------------------------------------------------------------
// encoding (session 2)
// ---------------------------------------------------------------------------

fn encoding(args: &[String]) {
    let sample: usize = args[0].parse().unwrap();
    for file in &args[1..] {
        let started = Instant::now();
        let bytes = std::fs::read(file).unwrap();
        let read_seconds = started.elapsed().as_secs_f64();
        let started = Instant::now();
        let summary = rustred::propagator::custom::inspect_custom_payload(&bytes).unwrap();
        let inspect_seconds = started.elapsed().as_secs_f64();
        let envelope = rustred::persistence::inspect_program(
            &bytes,
            rustred::persistence::BinaryIoLimits::default(),
        )
        .unwrap();
        let sections: Vec<Value> = (envelope.sections().iter())
            .map(|section| json!([format!("{:?}", section.tag), section.bytes.len()]))
            .collect();
        let before = rss().0;
        let stats =
            rustred::propagator::custom::custom_payload_coefficient_stats(&bytes, sample).unwrap();
        let after = rss();
        println!(
            "{}",
            json!({"file": file, "bytes": bytes.len(), "rules": summary.rules(), "sections": sections,
                   "read_seconds": read_seconds, "inspect_seconds": inspect_seconds,
                   "decode_seconds": stats.decode_seconds, "rss_after_decode_gb": after.0,
                   "rss_before_decode_gb": before, "peak_gb": after.1,
                   "coefficients": stats.coefficients, "numerator_terms": stats.numerator_terms,
                   "denominator_terms": stats.denominator_terms,
                   "max_numerator_degree": stats.max_numerator_degree,
                   "max_denominator_degree": stats.max_denominator_degree,
                   "sampled": stats.sampled, "sampled_expanded_digits": stats.sampled_expanded_digits,
                   "sampled_factored_digits": stats.sampled_factored_digits,
                   "sampled_expanded_terms": stats.sampled_expanded_terms,
                   "sampled_factored_terms": stats.sampled_factored_terms,
                   "sampled_factors": stats.sampled_factors, "factor_seconds": stats.factor_seconds})
        );
    }
}

// ---------------------------------------------------------------------------
// check
// ---------------------------------------------------------------------------

fn exact() -> ExactAlgebraLimits {
    ExactAlgebraLimits::default()
}

/// sampled-replay: the bounded-memory replay of the same recorded trace at
/// vectors of sample points (memory = peak live slots x batch width x 8 B per
/// batch): `RUSTRED_SAMPLED_BATCH_POINTS` (default 128) sets the width.
/// A 12d2 final state recorded under `modular` continues as `sampled`.
fn modular_sampled(threads: usize) -> OrderedWeightArithmetic {
    let mut options = rustred::reduction::SampledOptions::default();
    if let Some(points) = std::env::var("RUSTRED_SAMPLED_BATCH_POINTS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        options.batch_points = points;
    }
    OrderedWeightArithmetic::ModularSampled(
        ModularCommon {
            threads,
            ..Default::default()
        },
        options,
    )
}

fn modular_polynomial(threads: usize) -> OrderedWeightArithmetic {
    OrderedWeightArithmetic::ModularPolynomial(
        ModularCommon {
            threads,
            ..Default::default()
        },
        PolynomialOptions::default(),
    )
}

/// P5L_STEP_CACHE=1: one in-memory Ordered step cache shared by every check request of this
/// process (as vakint keeps one per library), so warm repeats reuse the steps.
fn process_step_cache(
    library: &PLibrary,
) -> Option<std::sync::Arc<rustred::reduction::OrderedStepCache>> {
    static CACHE: std::sync::OnceLock<
        Option<std::sync::Arc<rustred::reduction::OrderedStepCache>>,
    > = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            (std::env::var("P5L_STEP_CACHE").as_deref() == Ok("1")).then(|| {
                rustred::reduction::OrderedStepCache::in_memory(
                    library.step_cache_binding().unwrap(),
                    Default::default(),
                )
            })
        })
        .clone()
}

fn reduce(library: &PLibrary, inputs: Vec<Input>) -> PReduction {
    // P5L_REDUCE_THREADS (default 1) and P5L_REDUCE_ARITH=sampled: threads and arithmetic of the check reductions
    let threads: usize = std::env::var("P5L_REDUCE_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let reduction = library
        .reduce(PReductionRequest {
            inputs,
            arithmetic: if std::env::var("P5L_REDUCE_ARITH").as_deref() == Ok("sampled") {
                OrderedWeightArithmetic::ModularSampled(
                    ModularCommon {
                        threads,
                        ..Default::default()
                    },
                    Default::default(),
                )
            } else {
                modular_polynomial(threads)
            },
            scheduler: OrderedSchedulerOptions::with_threads(threads),
            step_cache: process_step_cache(library),
            uncovered: PUncoveredPolicy::Reject,
            onto_masters: false,
            limits: ReductionLimits::default(),
            inspector: None,
        })
        .unwrap();
    // P5L_STEP_CACHE_MEASURE=1: the in-memory step cache's estimated vs allocator-measured resident bytes
    if std::env::var("P5L_STEP_CACHE_MEASURE").as_deref() == Ok("1")
        && let Some(cache) = process_step_cache(library)
    {
        let (estimated, structural) = cache.measure_resident_bytes();
        let s = cache.statistics();
        let tail = cache.tail_statistics();
        let rss = std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|statm| statm.split_whitespace().nth(1)?.parse::<u64>().ok())
            .map_or(0, |pages| pages * 4096);
        eprintln!(
            "step-cache-measure records {} estimated {estimated} structural {structural} ratio {:.2} evicted {} \
             tail {:?} rss {rss}",
            s.records,
            structural as f64 / estimated.max(1) as f64,
            s.evicted_shards,
            tail.map(|t| (
                t.entries,
                t.edges,
                t.values + t.coefficients + t.guards,
                t.added_bytes,
                t.full
            )),
        );
    }
    reduction
}

/// User + system CPU seconds of this process so far (/proc/self/stat, clock ticks of 1/100 s).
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

fn terms_digest(value: &PReduction) -> String {
    use std::hash::{Hash, Hasher};
    let mut t: Vec<String> = value.terms.iter().map(|x| format!("{x:?}")).collect();
    t.sort();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    t.hash(&mut h);
    format!("{:016x}", h.finish())
}

fn mul(a: u64, b: u64) -> u64 {
    ((a as u128 * b as u128) % P as u128) as u64
}

fn add(a: u64, b: u64) -> u64 {
    (a + b) % P
}

fn sub(a: u64, b: u64) -> u64 {
    (a + P - b) % P
}

fn pow(mut a: u64, mut e: u64) -> u64 {
    let mut r = 1;
    while e > 0 {
        if e & 1 == 1 {
            r = mul(r, a);
        }
        a = mul(a, a);
        e >>= 1;
    }
    r
}

fn inv(a: u64) -> u64 {
    assert!(a != 0, "division by zero mod p");
    pow(a, P - 2)
}

fn modp_i64(v: i64) -> u64 {
    if v >= 0 {
        v as u64 % P
    } else {
        sub(0, (-v) as u64 % P)
    }
}

fn modp_decimal(text: &str) -> u64 {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let mut r = 0u64;
    for c in digits.bytes() {
        r = add(mul(r, 10), u64::from(c - b'0'));
    }
    if negative { sub(0, r) } else { r }
}

/// `c(d)` modulo `p` (one variable `d`).
fn eval(c: &Coefficient, d: u64) -> u64 {
    let poly = |monomials: Vec<(Vec<u16>, String)>| {
        let mut sum = 0;
        for (exponents, coefficient) in monomials {
            let e = exponents.first().copied().unwrap_or(0);
            sum = add(sum, mul(modp_decimal(&coefficient), pow(d, u64::from(e))));
        }
        sum
    };
    let numerator: Vec<_> = (&c.numerator)
        .into_iter()
        .map(|m| (m.exponents.to_vec(), m.coefficient.to_string()))
        .collect();
    let denominator: Vec<_> = (&c.denominator)
        .into_iter()
        .map(|m| (m.exponents.to_vec(), m.coefficient.to_string()))
        .collect();
    mul(poly(numerator), inv(poly(denominator)))
}

fn key(powers: &[i64]) -> IntegralKey {
    IntegralKey::try_new(powers.iter().copied()).unwrap()
}

fn line_slots(p: &Presentation) -> Vec<usize> {
    (0..p.slots.len())
        .filter(|&s| matches!(p.slots[s], Slot::Line(_)))
        .collect()
}

/// `numerator * top(powers)` lowered onto keys of the top presentation (exact rationals as `Coefficient`s).
fn cell_inputs(
    library: &PLibrary,
    top: PresentationId,
    powers: &[i64],
    dots: &[(usize, usize)],
) -> Vec<Input> {
    let p = library.presentation(top);
    let context = library.coefficient_context();
    let loops = usize::from(p.loops);
    let arity = p.slots.len();
    // polynomial over slot exponents with Coefficient values
    let mut product: BTreeMap<Vec<u32>, Coefficient> =
        BTreeMap::from([(vec![0u32; arity], context.one())]);
    for &(a, b) in dots {
        let unit = |i: usize| {
            let mut row = vec![0i64; loops + 1];
            row[i] = 1;
            row
        };
        let form = p.express_scalar_product(&unit(a), &unit(b)).unwrap();
        let rational = |r: &symbolica::domains::rational::Rational| {
            let n = context.integer(i64::try_from(r.numerator_ref().clone()).unwrap());
            let d = context.integer(i64::try_from(r.denominator_ref().clone()).unwrap());
            context.try_div(&n, &d, exact()).unwrap()
        };
        let mut next: BTreeMap<Vec<u32>, Coefficient> = BTreeMap::new();
        let mut put = |monomial: Vec<u32>, value: Coefficient| {
            let entry = next.entry(monomial).or_insert_with(|| context.integer(0));
            *entry = context.try_add(entry, &value, exact()).unwrap();
        };
        for (monomial, coefficient) in &product {
            if !form.constant.is_zero() {
                put(
                    monomial.clone(),
                    context
                        .try_mul(coefficient, &rational(&form.constant), exact())
                        .unwrap(),
                );
            }
            for (slot, value) in &form.terms {
                let mut shifted = monomial.clone();
                shifted[usize::from(*slot)] += 1;
                put(
                    shifted,
                    context
                        .try_mul(coefficient, &rational(value), exact())
                        .unwrap(),
                );
            }
        }
        product = next.into_iter().filter(|(_, c)| !c.is_zero()).collect();
    }
    product
        .into_iter()
        .map(|(monomial, c)| {
            let k: Vec<i64> = (0..arity)
                .map(|slot| {
                    powers.get(slot).copied().unwrap_or(0).max(0) - i64::from(monomial[slot])
                })
                .collect();
            (top, key(&k), c)
        })
        .collect()
}

/// RustRed's ordinary IBP rows of `p`'s family (indexed).
fn ibp_rows(
    p: &Presentation,
) -> (
    rustred::algebra::IndexedCoefficientContext,
    Vec<ParametricRelation>,
) {
    let generator = ParametricIbpGenerator::try_new(&p.family).unwrap();
    let batch = generator.prepare_ordinary_ibp().unwrap();
    let rows = (0..batch.len()).map(|row| batch.generate(row)).collect();
    let relations = batch.complete(rows).unwrap().into_relations();
    (generator.context().clone(), relations)
}

/// The rows at `seed`: per relation, (powers, coefficient in Q(d)).
fn rows_at(
    rows: &(
        rustred::algebra::IndexedCoefficientContext,
        Vec<ParametricRelation>,
    ),
    seed: &[i64],
) -> Vec<Vec<(Vec<i64>, Coefficient)>> {
    let (indexed, relations) = rows;
    relations
        .iter()
        .map(|relation| {
            let mut terms = Vec::new();
            for (shift, value) in relation.terms() {
                let (value, _) = indexed
                    .specialize(value, seed, IndexedAlgebraLimits::default())
                    .unwrap();
                if value.is_zero() {
                    continue;
                }
                let powers: Vec<i64> = seed
                    .iter()
                    .zip(shift.values())
                    .map(|(a, b)| a + b)
                    .collect();
                terms.push((powers, value));
            }
            terms
        })
        .collect()
}

/// Laporta weight: larger = more complex = eliminated first.
fn weight(powers: &[i64], lines: &[usize]) -> (i64, i64, i64, Vec<i64>) {
    let dots: i64 = lines.iter().map(|&s| (powers[s] - 1).max(0)).sum();
    let rank: i64 = powers.iter().map(|&n| (-n).max(0)).sum();
    (dots + rank, rank, dots, powers.to_vec())
}

/// A top-sector Laporta modulo subsectors over Z_p at one numeric d.
struct Laporta {
    ids: HashMap<Vec<i64>, usize>,
    keys: Vec<Vec<i64>>,
    order: Vec<(i64, i64, i64, Vec<i64>)>,
    pivots: HashMap<usize, Vec<(usize, u64)>>,
    lines: Vec<usize>,
}

impl Laporta {
    fn id(&mut self, powers: &[i64]) -> usize {
        if let Some(&id) = self.ids.get(powers) {
            return id;
        }
        let id = self.keys.len();
        self.ids.insert(powers.to_vec(), id);
        self.keys.push(powers.to_vec());
        self.order.push(weight(powers, &self.lines));
        id
    }

    /// Sort a sparse row, most complex first, merging duplicates.
    fn normal(&self, row: BTreeMap<usize, u64>) -> Vec<(usize, u64)> {
        let mut v: Vec<(usize, u64)> = row.into_iter().filter(|(_, c)| *c != 0).collect();
        v.sort_by(|a, b| self.order[b.0].cmp(&self.order[a.0]));
        v
    }

    /// Reduce `row` until its most complex term has no pivot; returns it (possibly empty).
    fn reduce_head(&self, row: Vec<(usize, u64)>) -> Vec<(usize, u64)> {
        let mut row = row;
        loop {
            let Some(&(head, c)) = row.first() else {
                return row;
            };
            let Some(pivot) = self.pivots.get(&head) else {
                return row;
            };
            let mut map: BTreeMap<usize, u64> = row.iter().copied().collect();
            for &(id, value) in pivot {
                let entry = map.entry(id).or_insert(0);
                *entry = sub(*entry, mul(c, value));
            }
            row = self.normal(map);
        }
    }

    fn insert(&mut self, row: Vec<(usize, u64)>) {
        let row = self.reduce_head(row);
        if let Some(&(head, c)) = row.first() {
            let scale = inv(c);
            let normalised = row.iter().map(|&(id, v)| (id, mul(v, scale))).collect();
            self.pivots.insert(head, normalised);
        }
    }

    /// Fully reduce one integral: `target = Sum c_K K` over integrals without a pivot.
    fn express(&self, target: usize) -> BTreeMap<usize, u64> {
        let mut map: BTreeMap<usize, u64> = BTreeMap::from([(target, 1)]);
        loop {
            let next = map
                .iter()
                .filter(|(id, c)| **c != 0 && self.pivots.contains_key(id))
                .max_by(|a, b| self.order[*a.0].cmp(&self.order[*b.0]))
                .map(|(&id, &c)| (id, c));
            let Some((id, c)) = next else { break };
            map.remove(&id);
            for &(other, value) in &self.pivots[&id] {
                if other == id {
                    continue;
                }
                let entry = map.entry(other).or_insert(0);
                *entry = sub(*entry, mul(c, value));
            }
        }
        map.retain(|_, c| *c != 0);
        map
    }
}

/// Every key of the sector `sector` (its lines at power >= 1) of `p` with dots <= `dots` on the sector lines and
/// numerator rank <= `rank` on the other slots.
fn top_box(p: &Presentation, sector: &[usize], dots: i64, rank: i64) -> Vec<Vec<i64>> {
    let arity = p.slots.len();
    let on: Vec<bool> = (0..arity).map(|s| sector.contains(&s)).collect();
    let mut out = Vec::new();
    let mut powers = vec![0i64; arity];
    fn walk(
        slot: usize,
        dots: i64,
        rank: i64,
        on: &[bool],
        powers: &mut Vec<i64>,
        out: &mut Vec<Vec<i64>>,
    ) {
        if slot == powers.len() {
            out.push(powers.clone());
            return;
        }
        if on[slot] {
            for e in 0..=dots {
                powers[slot] = 1 + e;
                walk(slot + 1, dots - e, rank, on, powers, out);
            }
        } else {
            for r in 0..=rank {
                powers[slot] = -r;
                walk(slot + 1, dots, rank - r, on, powers, out);
            }
        }
        powers[slot] = 0;
    }
    walk(0, dots, rank, &on, &mut powers, &mut out);
    out
}

fn in_top(powers: &[i64], lines: &[usize]) -> bool {
    lines.iter().all(|&s| powers[s] >= 1)
}

/// The top-sector part of a reduction at numeric d: terminal id -> value.
fn top_part(
    library: &PLibrary,
    reduction: &PReduction,
    class: rustred::propagator::OwnerClassId,
    d: u64,
) -> BTreeMap<u32, u64> {
    let mut out = BTreeMap::new();
    for term in &reduction.terms {
        if let PBasis::Residual(id) = &term.basis
            && let PTerminal::Residual { owner, .. } = &library.terminals()[id.0 as usize]
            && *owner == class
        {
            let entry = out.entry(id.0).or_insert(0);
            *entry = add(*entry, eval(&term.coefficient, d));
        }
    }
    out.retain(|_, v| *v != 0);
    out
}

/// solve-core: the library as the direct solver's sector server and oracle. Every key is reduced once, exactly
/// (ModularPolynomial), and memoised; values at a point are its coefficients evaluated there. Library terms are
/// named `basis tag` (the `reduce` output's naming) and numbered in order of first appearance.
struct LibraryServer {
    library: Arc<PLibrary>,
    top: PresentationId,
    arity: usize,
    threads: usize,
    step_cache: Option<Arc<rustred::reduction::OrderedStepCache>>,
    memo: HashMap<rustred::direct::Key, Vec<(u32, Coefficient)>>,
    names: Vec<String>,
    ids: HashMap<String, u32>,
    reductions: usize,
    seconds: f64,
}

impl LibraryServer {
    fn term_name(&self, term: &rustred::propagator::library::PTerm) -> String {
        let basis = match &term.basis {
            PBasis::Residual(id) => match self.library.residual_terminal(*id) {
                Ok(Some(named)) => format!("PResidual({}, {:?})", named.node, named.key.powers()),
                _ => format!("{:?}", term.basis),
            },
            other => format!("{other:?}"),
        };
        format!("{basis} {:?}", term.tag)
    }

    fn exact(&mut self, keys: &[rustred::direct::Key]) -> Result<(), rustred::direct::DirectError> {
        let started = Instant::now();
        for k in keys {
            if self.memo.contains_key(k) {
                continue;
            }
            let one = self.library.coefficient_context().one();
            let request = PReductionRequest {
                inputs: vec![(self.top, key(&k.to_vec(self.arity)), one)],
                arithmetic: modular_polynomial(self.threads),
                scheduler: OrderedSchedulerOptions::with_threads(self.threads),
                step_cache: self.step_cache.clone(),
                uncovered: PUncoveredPolicy::Reject,
                onto_masters: false,
                limits: ReductionLimits::default(),
                inspector: None,
            };
            let reduction = self.library.reduce(request).map_err(|e| {
                rustred::direct::DirectError::Server(format!("library: {} : {e}", k.text(self.arity)))
            })?;
            self.reductions += 1;
            let mut terms = Vec::with_capacity(reduction.terms.len());
            for term in &reduction.terms {
                let name = self.term_name(term);
                let id = match self.ids.get(&name) {
                    Some(&id) => id,
                    None => {
                        self.names.push(name.clone());
                        let id = self.names.len() as u32 - 1;
                        self.ids.insert(name, id);
                        id
                    }
                };
                terms.push((id, term.coefficient.clone()));
            }
            self.memo.insert(*k, terms);
        }
        self.seconds += started.elapsed().as_secs_f64();
        Ok(())
    }

    /// The library's value of `k` at `point`: (term id, coefficient mod p), merged, nonzero.
    fn value(
        &self,
        k: &rustred::direct::Key,
        point: rustred::direct::Point,
    ) -> Result<BTreeMap<u32, u64>, rustred::direct::DirectError> {
        let p = point.prime;
        let mut out: BTreeMap<u32, u64> = BTreeMap::new();
        for (id, c) in &self.memo[k] {
            let v = rustred::direct::eval_coefficient(c, point.d, p)?;
            let e = out.entry(*id).or_insert(0);
            *e = ((*e as u128 + v as u128) % p as u128) as u64;
        }
        out.retain(|_, v| *v != 0);
        Ok(out)
    }
}

impl rustred::direct::SectorServer for LibraryServer {
    fn serve(
        &mut self,
        _sector: u32,
        keys: &[rustred::direct::Key],
        point: rustred::direct::Point,
    ) -> Result<Vec<Vec<(u32, u64)>>, rustred::direct::DirectError> {
        self.exact(keys)?;
        keys.iter()
            .map(|k| Ok(self.value(k, point)?.into_iter().collect()))
            .collect()
    }

    fn external_name(&self, id: u32) -> String {
        self.names[id as usize].clone()
    }
}

/// The solver's answer for every target mapped onto library terms (each family master through the library),
/// compared with the library's own reduction of the target: (number of targets that differ, first difference).
fn direct_compare(
    server: &mut LibraryServer,
    sol: &rustred::direct::Solution,
) -> Result<(usize, Option<String>), rustred::direct::DirectError> {
    use rustred::direct::MasterRef;
    let n = server.arity;
    let p = sol.point.prime;
    let masters: Vec<rustred::direct::Key> = sol
        .coefficients
        .iter()
        .flatten()
        .filter_map(|(m, _)| match m {
            MasterRef::Family(k) => Some(*k),
            MasterRef::External(_) => None,
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    server.exact(&masters)?;
    server.exact(&sol.targets)?;
    let mut differ = 0usize;
    let mut first = None;
    for (t, c) in sol.targets.iter().zip(&sol.coefficients) {
        let mut mine: BTreeMap<u32, u64> = BTreeMap::new();
        for (m, v) in c {
            let image: BTreeMap<u32, u64> = match m {
                MasterRef::Family(k) => server.value(k, sol.point)?,
                MasterRef::External(id) => BTreeMap::from([(*id, 1)]),
            };
            for (id, x) in image {
                let e = mine.entry(id).or_insert(0);
                *e = ((*e as u128 + (*v as u128) * (x as u128) % p as u128) % p as u128) as u64;
            }
        }
        mine.retain(|_, v| *v != 0);
        let want = server.value(t, sol.point)?;
        if mine != want {
            differ += 1;
            if first.is_none() {
                first = Some(format!(
                    "target {}: solver {:?} library {:?}",
                    t.text(n),
                    mine.iter().map(|(i, v)| (server.names[*i as usize].clone(), *v)).collect::<Vec<_>>(),
                    want.iter().map(|(i, v)| (server.names[*i as usize].clone(), *v)).collect::<Vec<_>>()
                ));
            }
        }
    }
    Ok((differ, first))
}

fn direct_point(text: Option<String>, prime: u64) -> rustred::direct::Point {
    use rustred::direct::Point;
    let parse = |x: &str| -> i64 { x.trim().parse().unwrap_or_else(|_| panic!("--d {x}")) };
    match text {
        None => Point::new(rustred::direct::ENGINE_D0, prime),
        Some(t) => match t.split_once('/') {
            Some((a, b)) => Point::rational(parse(a), parse(b), prime),
            None => match t.trim().parse::<u64>() {
                Ok(v) => Point::new(v, prime),
                Err(_) => Point::rational(parse(&t), 1, prime),
            },
        },
    }
    .unwrap_or_else(|e| panic!("{e}"))
}

fn direct_cli(args: &[String]) {
    use rustred::direct::{
        self, Key, LearnOptions, SectorServer, SymmetryMode, SymmetrySource, System, keys_in_box,
    };
    use rustred::propagator::lane::OwnerLane;
    let (library, load_seconds) = load(&args[0], false);
    let top_name = args[1].clone();
    let mut rest: Vec<String> = args[2..].to_vec();
    let mut take = |flag: &str| -> Vec<String> {
        let mut out = Vec::new();
        while let Some(at) = rest.iter().position(|a| a == flag) {
            rest.remove(at);
            if flag.starts_with("--no-") || flag == "--verbose" {
                out.push(String::new());
            } else {
                out.push(rest.remove(at));
            }
        }
        out
    };
    let keys_args = take("--keys");
    let keys_files = take("--keys-file");
    let boxes = take("--targets-box");
    let d_arg = take("--d").pop();
    let prime: u64 = take("--prime").pop().map_or(direct::ENGINE_PRIME, |v| v.parse().unwrap());
    let d2_arg = take("--d2").pop();
    let prime2: u64 = take("--prime2").pop().map_or(prime, |v| v.parse().unwrap());
    let serve = take("--serve").pop().unwrap_or_else(|| "none".into());
    let symmetry = match take("--symmetry").pop().as_deref().unwrap_or("all") {
        "none" => SymmetryMode::None,
        "top" => SymmetryMode::Top,
        "all" => SymmetryMode::All,
        other => panic!("--symmetry {other}"),
    };
    let masters = take("--masters").pop();
    let excess = take("--excess").pop();
    let max_level = take("--max-level").pop();
    let plan_out = take("--plan-out").pop();
    let seeds_mode = take("--seeds").pop();
    let out = take("--out").pop();
    let threads: usize = take("--threads").pop().map_or(1, |v| v.parse().unwrap());
    let verbose = !take("--verbose").is_empty();
    let compare = take("--no-compare").is_empty();
    assert!(rest.is_empty(), "direct: unknown arguments {rest:?}");
    let top = library
        .top_presentation(&top_name)
        .unwrap_or_else(|| panic!("top {top_name}"));
    let presentation = Arc::clone(&library.presentations()[top.0 as usize]);
    let n = presentation.slots.len();
    let lines: Vec<bool> = presentation
        .slots
        .iter()
        .map(|s| matches!(s, Slot::Line(_)))
        .collect();
    let source = if symmetry == SymmetryMode::None {
        SymmetrySource::None
    } else {
        SymmetrySource::Presentation(Arc::clone(&presentation))
    };
    let t_sys = Instant::now();
    let system = System::new(&presentation.family, &lines, &top_name, source).unwrap_or_else(|e| panic!("{e}"));
    let sys_seconds = t_sys.elapsed().as_secs_f64();
    let parse = |t: &str| Key::parse(t).unwrap_or_else(|e| panic!("{e}"));
    let mut targets: Vec<Key> = Vec::new();
    for k in &keys_args {
        targets.extend(k.split(';').filter(|x| !x.trim().is_empty()).map(|x| parse(x.trim())));
    }
    for f in &keys_files {
        for line in std::fs::read_to_string(f).unwrap().lines() {
            let t = line.split('\t').next().unwrap_or("").trim();
            if !t.is_empty() && !t.starts_with('#') {
                targets.push(parse(t));
            }
        }
    }
    for bx in &boxes {
        let v: Vec<u32> = bx.split(',').map(|x| x.trim().parse().unwrap()).collect();
        targets.extend(keys_in_box(system.top(), n, v[0], v[1], v[0] + v[1]));
    }
    let mut seen = std::collections::HashSet::new();
    targets.retain(|k| seen.insert(*k));
    assert!(!targets.is_empty(), "direct: no targets");
    let point = direct_point(d_arg, prime);
    let point2 = d2_arg.map(|t| direct_point(Some(t), prime2));
    let mut options = LearnOptions {
        symmetry,
        verbose,
        ..Default::default()
    };
    if let Some(m) = masters {
        options.preferred = m.split(';').filter(|x| !x.trim().is_empty()).map(|x| parse(x.trim())).collect();
    }
    if let Some(e) = excess {
        options.master_excess = e.parse().unwrap();
    }
    if let Some(l) = max_level {
        options.max_level = l.parse().unwrap();
    }
    if let Some(m) = seeds_mode {
        options.seeds = match m.as_str() {
            "box" => direct::SeedMode::Box,
            _ => direct::SeedMode::Staircase,
        };
    }
    // which sectors the library serves
    let census = library.census();
    let lane_of = |mask: u32| -> Option<OwnerLane> {
        match census.sectors.get(&(top, u64::from(mask))) {
            Some(PSectorFate::Owner { class, .. }) => library.owner(*class).map(|o| o.spec.lane),
            _ => None,
        }
    };
    let top_mask = system.top();
    let served = |mask: u32| -> bool {
        if mask == top_mask {
            return false;
        }
        match serve.as_str() {
            "none" => false,
            "all" => lane_of(mask).is_some(),
            "closed" => matches!(
                lane_of(mask),
                Some(OwnerLane::Insertion | OwnerLane::Carpet | OwnerLane::Triangle | OwnerLane::Diamond | OwnerLane::SeriesParallel)
            ),
            other => panic!("--serve {other}: none|closed|all"),
        }
    };
    let step_cache = library
        .step_cache_binding()
        .ok()
        .map(|b| rustred::reduction::OrderedStepCache::in_memory(b, Default::default()));
    let mut server = LibraryServer {
        library: Arc::clone(&library),
        top,
        arity: n,
        threads,
        step_cache,
        memo: HashMap::new(),
        names: Vec::new(),
        ids: HashMap::new(),
        reductions: 0,
        seconds: 0.0,
    };
    let t_learn = Instant::now();
    let rss_before = rustred::direct::rss_bytes();
    let (plan, sol, stats) = direct::learn(&system, &targets, point, &options, &served, Some(&mut server))
        .unwrap_or_else(|e| {
            eprintln!("direct: {e}");
            std::process::exit(3)
        });
    let learn_seconds = t_learn.elapsed().as_secs_f64();
    let serve_seconds_learn = server.seconds;
    let names_snapshot = server.names.clone();
    let name = |id: u32| names_snapshot[id as usize].clone();
    print!("{}", direct::solution_tsv(&sol, n, &name));
    let js = direct::learn_stats_json(&stats, n);
    eprintln!(
        "direct learn {top_name}: {} targets, {} sectors ({} served), {} seeds, {} rows generated, {} kept, nnz {} -> {}, \
         top-down {:.3} s, replay {:.3} s (served {:.3} s), library {serve_seconds_learn:.3} s, peak {:.3} GB (before {:.3} GB)",
        targets.len(),
        js["sectors"],
        js["served_sectors"],
        js["seeds"],
        js["rows_generated"],
        js["rows_kept"],
        js["nnz_in"],
        js["nnz_u"],
        stats.seconds_top_down,
        stats.replay.seconds,
        stats.replay.seconds_served,
        stats.peak_rss as f64 / 1e9,
        rss_before as f64 / 1e9
    );
    let mut report = json!({
        "package": args[0], "top": top_name, "presentation": top.0, "arity": n, "load_seconds": load_seconds,
        "system_seconds": sys_seconds, "serve": serve, "targets": targets.len(),
        "point": {"d": point.d.to_string(), "prime": point.prime.to_string()},
        "learn": js, "learn_wall_seconds": learn_seconds, "library_seconds_in_learn": serve_seconds_learn,
        "masters": sol.coefficients.iter().flatten().map(|(m, _)| *m).collect::<BTreeSet<_>>().len(),
    });
    let mut bad = false;
    if compare {
        let t = Instant::now();
        let (differ, first) = direct_compare(&mut server, &sol).unwrap_or_else(|e| panic!("{e}"));
        eprintln!(
            "direct oracle at d={} p={}: {} of {} targets differ from the library{} ({:.3} s, {} library reductions so far)",
            point.d,
            point.prime,
            differ,
            targets.len(),
            first.as_ref().map(|f| format!("; first: {f}")).unwrap_or_default(),
            t.elapsed().as_secs_f64(),
            server.reductions
        );
        report["oracle"] = json!({"differ": differ, "first": first, "seconds": t.elapsed().as_secs_f64()});
        bad |= differ > 0;
    }
    if let Some(path) = &plan_out {
        let mut f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
        plan.write(&mut f).unwrap();
    }
    if let Some(p2) = point2 {
        let (replayed, rs) = direct::replay(&system, &plan, p2, Some(&mut server)).unwrap_or_else(|e| panic!("{e}"));
        let (_, fresh, fs) = direct::learn(&system, &targets, p2, &options, &served, Some(&mut server))
            .unwrap_or_else(|e| panic!("{e}"));
        let equal = replayed == fresh;
        eprintln!(
            "direct second point d={} p={}: replay {:.3} s (served {:.3} s), fresh learn {:.3} s + {:.3} s; replay == fresh: {equal}",
            p2.d, p2.prime, rs.seconds, rs.seconds_served, fs.seconds_top_down, fs.replay.seconds
        );
        let mut second = json!({"d": p2.d.to_string(), "prime": p2.prime.to_string(),
            "replay": direct::replay_stats_json(&rs), "fresh_learn": direct::learn_stats_json(&fs, n),
            "replay_equals_fresh": equal});
        bad |= !equal;
        if compare {
            let (differ, first) = direct_compare(&mut server, &replayed).unwrap_or_else(|e| panic!("{e}"));
            eprintln!(
                "direct oracle at d={} p={}: {differ} of {} targets differ from the library{}",
                p2.d,
                p2.prime,
                targets.len(),
                first.as_ref().map(|f| format!("; first: {f}")).unwrap_or_default()
            );
            second["oracle"] = json!({"differ": differ, "first": first});
            bad |= differ > 0;
        }
        report["second_point"] = second;
    }
    report["library_reductions"] = json!(server.reductions);
    report["library_seconds"] = json!(server.seconds);
    report["external_terms"] = json!(server.names.len());
    report["peak_rss_bytes"] = json!(rustred::direct::peak_rss_bytes());
    let _ = server.external_name(0).len();
    if let Some(path) = out {
        std::fs::write(&path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    }
    if bad {
        std::process::exit(1);
    }
}

fn check(args: &[String]) {
    let (library, load_seconds) = load(&args[0], false);
    let top_name = &args[1];
    let dots: i64 = args[2].parse().unwrap();
    let rank: usize = args[3].parse().unwrap();
    let ibp_seeds: usize = args[4].parse().unwrap();
    let lap_dots: i64 = args[5].parse().unwrap();
    let lap_rank: i64 = args[6].parse().unwrap();
    let top = library
        .top_presentation(top_name)
        .unwrap_or_else(|| panic!("top {top_name}"));
    let p = Arc::clone(&library.presentations()[top.0 as usize]);
    let all_lines = line_slots(&p);
    let forced = p.forced_axes();
    // The sector of (B) and (C): the top sector, or (P5L_SECTOR=custom) the largest sector of the top whose class
    // is owned in an imported (Caller) presentation, so the check crosses a route into an imported owner.
    let lines: Vec<usize> = match std::env::var("P5L_SECTOR").as_deref() {
        Ok("custom") => {
            let mut best: Option<(u32, u64)> = None;
            for (&(presentation, support), fate) in
                library.census().sectors.range((top, 0)..=(top, u64::MAX))
            {
                debug_assert_eq!(presentation, top);
                if let PSectorFate::Owner { class, .. } = fate {
                    let owner = library.owner(*class).unwrap();
                    let kind = &library.presentation(owner.spec.presentation).kind;
                    let size = (support & !forced).count_ones();
                    if matches!(kind, PresentationKind::Caller)
                        && best.is_none_or(|(b, _)| size > b)
                    {
                        best = Some((size, support));
                    }
                }
            }
            let (_, support) =
                best.expect("no sector of the top is owned by an imported presentation");
            all_lines
                .iter()
                .copied()
                .filter(|&s| support >> s & 1 == 1)
                .collect()
        }
        _ => all_lines.clone(),
    };
    let support = lines.iter().fold(0u64, |m, &s| m | 1 << s) | forced;
    let class = match library.census().sectors.get(&(top, support)) {
        Some(PSectorFate::Owner { class, .. }) => *class,
        other => panic!("sector {support:#x} fate {other:?}"),
    };
    let owner = library.owner(class).unwrap();
    let owner_kind = format!("{:?}", library.presentation(owner.spec.presentation).kind);
    eprintln!(
        "top {top_name}: presentation {}, {} lines; check sector {support:#x} ({} lines), owner lane {:?}, presentation {} {}",
        top.0,
        all_lines.len(),
        lines.len(),
        owner.spec.lane,
        owner.spec.presentation.0,
        owner_kind
    );
    let context = library.coefficient_context().clone();

    // (A) the cell.
    let mut powers = vec![0i64; p.slots.len()];
    for &s in &all_lines {
        powers[s] = 1;
    }
    powers[all_lines[0]] += dots;
    let pool: Vec<(usize, usize)> = {
        let l = usize::from(p.loops);
        vec![(0, l), (1, l), (0, 2), (1, 3), (2, l), (3, 4)]
    };
    let numerator: Vec<(usize, usize)> = match rank {
        0 => vec![],
        2 => pool[..2].to_vec(),
        4 => pool[..3].to_vec(),
        6 => pool[..4].to_vec(),
        8 => pool[..6].to_vec(),
        _ => panic!("rank {rank}"),
    };
    let inputs = cell_inputs(&library, top, &powers, &numerator);
    let t = Instant::now();
    let cpu0 = process_cpu_seconds();
    let value = reduce(&library, inputs.clone());
    let reduce_seconds = t.elapsed().as_secs_f64();
    let reduce_cpu = process_cpu_seconds() - cpu0;
    eprintln!(
        "(A) {} inputs reduced in {reduce_seconds:.2} s: {} terms, cpu {reduce_cpu:.2} s, busy {:.2} threads, digest {} {}",
        inputs.len(),
        value.terms.len(),
        reduce_cpu / reduce_seconds.max(1e-9),
        terms_digest(&value),
        stamp()
    );
    // P5L_REDUCE_REPEAT=n: n warm repeats of the cell request in this process (timing, digest)
    let repeats: usize = std::env::var("P5L_REDUCE_REPEAT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    for r in 0..repeats {
        let t = Instant::now();
        let cpu0 = process_cpu_seconds();
        let again = reduce(&library, inputs.clone());
        let cpu = process_cpu_seconds() - cpu0;
        let wall = t.elapsed().as_secs_f64();
        eprintln!(
            "(A{}) warm repeat in {:.2} s: {} terms, cpu {:.2} s, busy {:.2} threads, digest {} (first {})",
            r + 1,
            wall,
            again.terms.len(),
            cpu,
            cpu / wall.max(1e-9),
            terms_digest(&again),
            terms_digest(&value)
        );
    }

    // (B) top sector vs Laporta modulo subsectors at three d.
    let ds = [(37, 7), (-11, 5), (9, 13)];
    let rows = ibp_rows(&p);
    // the same numerator on the check sector: lines outside it at power 0
    let mut sector_powers = vec![0i64; p.slots.len()];
    for &s in &lines {
        sector_powers[s] = 1;
    }
    sector_powers[lines[0]] += dots;
    let sector_inputs = if lines.len() == all_lines.len() {
        inputs.clone()
    } else {
        cell_inputs(&library, top, &sector_powers, &numerator)
    };
    let sector_value = if lines.len() == all_lines.len() {
        value.clone()
    } else {
        reduce(&library, sector_inputs.clone())
    };
    let targets: Vec<(Vec<i64>, Coefficient)> = (sector_inputs.iter())
        .filter(|(_, k, _)| in_top(&k.powers().to_vec(), &lines))
        .map(|(_, k, c)| (k.powers().to_vec(), c.clone()))
        .collect();
    let max_target_rank = targets
        .iter()
        .map(|(k, _)| k.iter().map(|&n| (-n).max(0)).sum::<i64>())
        .max()
        .unwrap_or(0);
    let lap_rank = lap_rank.max(max_target_rank);
    let lap_dots = lap_dots.max(dots);
    let seeds = top_box(&p, &lines, lap_dots, lap_rank);
    let t_rows = Instant::now();
    // rows at every seed in Q(d), once
    let seed_rows: Vec<Vec<Vec<(Vec<i64>, Coefficient)>>> =
        seeds.iter().map(|seed| rows_at(&rows, seed)).collect();
    eprintln!(
        "(B) {} top-sector targets, Laporta box dots <= {lap_dots}, ISP rank <= {lap_rank}: {} seeds, {} rows, built in {:.1} s {}",
        targets.len(),
        seeds.len(),
        seed_rows.iter().map(Vec::len).sum::<usize>(),
        t_rows.elapsed().as_secs_f64(),
        stamp()
    );
    let mut b_ok = true;
    let mut b_report = Vec::new();
    let mut master_cache: HashMap<Vec<i64>, PReduction> = HashMap::new();
    for &(dn, dd) in &ds {
        let d = mul(modp_i64(dn), inv(modp_i64(dd)));
        let t_lap = Instant::now();
        let mut lap = Laporta {
            ids: HashMap::new(),
            keys: Vec::new(),
            order: Vec::new(),
            pivots: HashMap::new(),
            lines: lines.clone(),
        };
        // seeds ordered simplest first (Laporta)
        let mut order: Vec<usize> = (0..seeds.len()).collect();
        order.sort_by(|&a, &b| weight(&seeds[a], &lines).cmp(&weight(&seeds[b], &lines)));
        let mut equations = 0usize;
        for &index in &order {
            for row in &seed_rows[index] {
                let mut map = BTreeMap::new();
                for (powers, value) in row {
                    if !in_top(powers, &lines) {
                        continue;
                    }
                    let id = lap.id(powers);
                    let entry = map.entry(id).or_insert(0);
                    *entry = add(*entry, eval(value, d));
                }
                let row = lap.normal(map);
                if !row.is_empty() {
                    equations += 1;
                    lap.insert(row);
                }
            }
        }
        let lap_seconds = t_lap.elapsed().as_secs_f64();
        // the library side: top part of the whole cell value
        let lib = top_part(&library, &sector_value, class, d);
        // Laporta side: Sum_i a_i(d) Sum_K c_iK top(Library(K))
        let mut combination: BTreeMap<Vec<i64>, u64> = BTreeMap::new();
        for (target, a) in &targets {
            let id = lap.id(target);
            let a = eval(a, d);
            for (k, c) in lap.express(id) {
                let entry = combination.entry(lap.keys[k].clone()).or_insert(0);
                *entry = add(*entry, mul(a, c));
            }
        }
        combination.retain(|_, v| *v != 0);
        let mut via = BTreeMap::<u32, u64>::new();
        for (k, c) in &combination {
            let reduction = master_cache
                .entry(k.clone())
                .or_insert_with(|| reduce(&library, vec![(top, key(k), context.one())]));
            for (id, v) in top_part(&library, reduction, class, d) {
                let entry = via.entry(id).or_insert(0);
                *entry = add(*entry, mul(*c, v));
            }
        }
        via.retain(|_, v| *v != 0);
        let equal = lib == via;
        b_ok &= equal;
        eprintln!(
            "(B) d = {dn}/{dd}: {equations} equations, {} pivots, {} integrals, {lap_seconds:.1} s; Laporta RHS integrals {} {:?}; library top part {lib:?} vs Laporta {via:?}: {}",
            lap.pivots.len(),
            lap.keys.len(),
            combination.len(),
            combination.keys().take(6).collect::<Vec<_>>(),
            if equal { "EQUAL" } else { "MISMATCH" }
        );
        b_report.push(json!({"d": format!("{dn}/{dd}"), "equations": equations, "pivots": lap.pivots.len(),
            "integrals": lap.keys.len(), "laporta_seconds": lap_seconds, "rhs_integrals": combination.len(),
            "library_top_terms": lib.len(), "equal": equal}));
    }

    // (C) IBP rows reduce to zero at random seeds (top sector and subsectors).
    let mut rng = SplitMix::new(0x5_1b5_11b ^ (rank as u64) << 8 ^ dots as u64);
    let mut c_rows = Vec::new();
    let mut c_ok = true;
    for s in 0..ibp_seeds {
        let mut seed = vec![0i64; p.slots.len()];
        for &l in &lines {
            seed[l] = if s % 2 == 1 && rng.below(5) == 0 {
                0
            } else {
                1
            };
        }
        let on: Vec<usize> = lines.iter().copied().filter(|&l| seed[l] == 1).collect();
        if !on.is_empty() {
            for _ in 0..rng.below(dots.max(1) as u64 + 1) {
                seed[on[rng.below(on.len() as u64) as usize]] += 1;
            }
        }
        let free: Vec<usize> = (0..seed.len()).filter(|&i| seed[i] == 0).collect();
        for _ in 0..rng.below(rank as u64 + 1) {
            seed[free[rng.below(free.len() as u64) as usize]] -= 1;
        }
        let t = Instant::now();
        let mut sum: BTreeMap<Vec<i64>, Coefficient> = BTreeMap::new();
        let at = rows_at(&rows, &seed);
        for row in &at {
            let w = context.integer(1 + rng.below(97) as i64);
            for (powers, value) in row {
                let term = context.try_mul(value, &w, exact()).unwrap();
                let entry = sum
                    .entry(powers.clone())
                    .or_insert_with(|| context.integer(0));
                *entry = context.try_add(entry, &term, exact()).unwrap();
            }
        }
        let combination: Vec<Input> = sum
            .into_iter()
            .filter(|(_, c)| !c.is_zero())
            .map(|(k, c)| (top, key(&k), c))
            .collect();
        let keys = combination.len();
        let reduction = reduce(&library, combination);
        let nonzero = reduction
            .terms
            .iter()
            .filter(|t| !t.coefficient.is_zero())
            .count();
        c_ok &= nonzero == 0;
        eprintln!(
            "(C) seed {s} {seed:?}: {} rows, {keys} keys, {nonzero} nonzero terms, {:.2} s {}",
            at.len(),
            t.elapsed().as_secs_f64(),
            if nonzero == 0 { "ZERO" } else { "NONZERO" }
        );
        c_rows.push(json!({"seed": seed, "rows": at.len(), "keys": keys, "nonzero_terms": nonzero, "seconds": t.elapsed().as_secs_f64()}));
    }
    let summary = json!({
        "top": top_name, "dots": dots, "rank": rank, "inputs": inputs.len(), "terms": value.terms.len(), "terms_text_digest": terms_digest(&value),
        "load_seconds": load_seconds, "reduce_seconds": reduce_seconds, "owner_lane": format!("{:?}", owner.spec.lane),
        "laporta": b_report, "laporta_equal": b_ok, "ibp_seeds": c_rows, "ibp_zero": c_ok,
        "peak_rss_gb": rss().1,
    });
    println!("{}", serde_json::to_string_pretty(&summary).unwrap());
    if !(b_ok && c_ok) {
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------
// edges: present every node (assembly step 3, no template checks) and build every rule-edge map
// ---------------------------------------------------------------------------

fn edges(families: &str, max_loops: u8, imports: Option<&str>) {
    use rustred::propagator::present::{edge_map, present_node};
    use rustred::propagator::topology::DagEdgeKind;
    let text = std::fs::read_to_string(families).unwrap();
    let (file, _) = load_p_families(&text).unwrap();
    let context = CoefficientContext::try_new(["d"]).unwrap();
    let entries: Vec<_> = (file.families.iter())
        .filter(|e| e.loops <= max_loops)
        .cloned()
        .collect();
    let mut presentations: Vec<Arc<Presentation>> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        presentations.push(Arc::new(
            entry
                .presentation(PresentationId(index as u32), &context)
                .unwrap(),
        ));
    }
    let tops = presentations.clone();
    let roots: Vec<_> = entries.iter().map(top_topology).collect();
    let dag = TopologyService::new().reduction_graph(&roots, ChildMode::ForcerTree);
    // imported presentations by graph key (as the assembly hook swaps them in)
    let mut imported: HashMap<Vec<u8>, (String, Presentation)> = HashMap::new();
    if let Some(imports) = imports {
        for line in std::fs::read_to_string(imports)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        {
            let fields: Vec<&str> = line.split('\t').collect();
            let record: Value =
                serde_json::from_str(&std::fs::read_to_string(fields[1]).unwrap()).unwrap();
            imported.insert(
                unhex(record["graph_key"].as_str().unwrap()),
                (fields[0].to_owned(), record_presentation(&record, &context)),
            );
        }
    }
    let mut swapped = 0;
    let mut node_presentation: Vec<Option<Arc<Presentation>>> = Vec::new();
    let mut lanes: BTreeMap<String, usize> = BTreeMap::new();
    for node in &dag.nodes {
        let id = PresentationId(presentations.len() as u32);
        let made = present_node(node, &tops, id, &context).unwrap();
        *lanes
            .entry(format!(
                "L{} {:?}{}",
                node.loops,
                made.decision.lane,
                if made.fallback.is_some() {
                    " (fallback)"
                } else {
                    ""
                }
            ))
            .or_default() += 1;
        let mut presentation = made.presentation;
        if made.decision.lane == rustred::propagator::lane::OwnerLane::Custom
            && let Some((_, import)) = imported.get(node.key.as_bytes())
        {
            let mut adapted = import.clone();
            adapted.id = id;
            adapted.node = Some(rustred::propagator::presentation::NodeRef {
                index: rustred::propagator::NodeIndex(node.index),
                graph_key: Arc::clone(&node.key.0),
            });
            adapted.validate().unwrap();
            presentation = Some(adapted);
            swapped += 1;
        }
        let p = presentation.map(Arc::new);
        if let Some(p) = &p {
            presentations.push(Arc::clone(p));
        }
        node_presentation.push(p);
    }
    eprintln!(
        "dag {} nodes; lanes {lanes:?}; {swapped} imported presentations swapped in",
        dag.nodes.len()
    );
    let (mut ok, mut failed) = (0, 0);
    for edge in &dag.edges {
        if edge.kind != DagEdgeKind::Rule {
            continue;
        }
        let (Some(parent), Some(child)) = (
            &node_presentation[edge.parent as usize],
            &node_presentation[edge.child as usize],
        ) else {
            continue;
        };
        match edge_map(parent, child, edge) {
            Ok(_) => ok += 1,
            Err(error) => {
                failed += 1;
                let pn = &dag.nodes[edge.parent as usize];
                let cn = &dag.nodes[edge.child as usize];
                println!(
                    "FAIL {} -> {}: {error}\n  parent L{} t{} eps{} {:?} kind {:?} graph {:?}\n  child  L{} t{} eps{} {:?} kind {:?} graph {:?}\n  fates {:?}\n  parent lines {:?}\n  child lines {:?}",
                    edge.parent,
                    edge.child,
                    pn.loops,
                    pn.t,
                    pn.eps_lines,
                    pn.action.kind(),
                    parent.kind,
                    pn.topo,
                    cn.loops,
                    cn.t,
                    cn.eps_lines,
                    cn.action.kind(),
                    child.kind,
                    cn.topo,
                    edge.fates,
                    parent
                        .slots
                        .iter()
                        .filter_map(|slot| match slot {
                            Slot::Line(l) => Some((l.momentum.clone(), l.eps_units)),
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                    child
                        .slots
                        .iter()
                        .filter_map(|slot| match slot {
                            Slot::Line(l) => Some((l.momentum.clone(), l.eps_units)),
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                );
            }
        }
    }
    println!("rule edges: {ok} ok, {failed} failed");
}
