//! rows_run (lane rows-run's tool, in the tree since batch 3, memlow2 0d40333e2): the heavy five-loop rows through the tangent-field sweep, one sweep per top
//! presentation. Every command loads the p library LIB (the release's `p_integral/p-library-1-5`).
//!
//! rows_run request LIB CAMPAIGN WORKERS DUMP...      what vakint's campaign route writes for an entry (rustred_p_sweep policy
//!                                                    Always, limit 0, campaign directory CAMPAIGN): per dumped five-loop request
//!                                                    (`VAKINT_DUMP_ORDERED_REQUEST`, schema vakint.p-request.v1, one channel) the
//!                                                    package <CAMPAIGN>/<L>L-<family>-<digest16>/{spec,demand,vakint}.json, made
//!                                                    by the same library call (`PLibrary::sweep_write`, label "<L>L <family>",
//!                                                    certificate on, workers = WORKERS) on the same inputs; written once
//! rows_run merge LIB OUT WORKERS SUMBY PKG...        one package OUT for all sums of the packages PKG (one top presentation):
//!                                                    SUMBY '-' keeps one right-hand side per sum (in the order of the package
//!                                                    names), or a TSV `<package name> TAB <sum index> TAB <key>` adds the sums
//!                                                    of one key into one right-hand side (keys in sorted order); OUT/members.json
//!                                                    says which right-hand side holds what
//! rows_run read LIB PKG OUT WORKERS ROWS [DUMP]      `PLibrary::sweep_read` of PKG/result.json onto the masters, as vakint's later
//!                                                    call does: the request is the DUMP's (the entry's own inputs, so its digest
//!                                                    must match) or, without DUMP, PKG's demand; terminal rows kept in / taken from
//!                                                    the directory ROWS ('-': none; kept although the release has no content
//!                                                    digest: trust_identity); OUT.<i> per right-hand side
//! rows_run cmp A B                                   two outputs: equal terms (text, or as sets of lines) or the differences
//! Every command prints a JSON line of wall, cpu and peak RSS on stderr at its end.
// memlow2: mimalloc serves the tool's allocations as it does the `rustred`
// CLI's (feature `mimalloc`, on by default): with the system allocator a
// library load's freed transients stayed resident in every command.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rustred::algebra::{Coefficient, CoefficientContext, ExactAlgebraLimits};
use rustred::family::IntegralKey;
use rustred::propagator::PresentationId;
use rustred::propagator::basis::parse_coefficient;
use rustred::propagator::library::{PBasis, PLibrary, PReduction};
use rustred::propagator::sweep::{PSweepOptions, PSweepRequest, SweepDemand, SweepSpec};
use rustred_app::propagator::{PLibraryOptions, PLibrarySource, load_p_library};

type Sum = Vec<(IntegralKey, Coefficient)>;

fn rss() -> (f64, f64) {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let get = |k: &str| {
        s.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
            / 1048576.0
    };
    (get("VmRSS:"), get("VmHWM:"))
}

fn cpu() -> f64 {
    let s = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let f: Vec<&str> = s
        .rsplit(')')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .collect();
    (f.get(11).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0)
        + f.get(12).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0))
        / 100.0
}

fn end(tag: &str, t: Instant, extra: &str) {
    let (now, peak) = rss();
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    eprintln!(
        "{{\"event\":\"end\",\"what\":\"{tag}\",\"wall_s\":{:.1},\"cpu_s\":{:.1},\"rss_gib\":{now:.2},\"peak_gib\":{peak:.2}{extra},\"epoch\":{epoch}}}",
        t.elapsed().as_secs_f64(),
        cpu(),
    );
}

fn fail(message: String) -> ! {
    println!("refused: {message}");
    eprintln!("refused: {message}");
    std::process::exit(3)
}

fn library(dir: &str) -> Arc<PLibrary> {
    let t = Instant::now();
    let lib = load_p_library(
        PLibrarySource::Directory(PathBuf::from(dir)),
        &PLibraryOptions {
            verify_descent: false,
        },
    )
    .unwrap_or_else(|e| {
        eprintln!("error: package refused: {e}");
        std::process::exit(6)
    });
    eprintln!(
        "{{\"event\":\"load\",\"seconds\":{:.1},\"peak_gib\":{:.2},\"presentations\":{},\"identity_chars\":{}}}",
        t.elapsed().as_secs_f64(),
        rss().1,
        lib.presentations().len(),
        lib.identity().len()
    );
    lib
}

fn read_json(path: &Path) -> serde_json::Value {
    let bytes = std::fs::read(path).unwrap_or_else(|e| fail(format!("{}: {e}", path.display())));
    serde_json::from_slice(&bytes).unwrap_or_else(|e| fail(format!("{}: {e}", path.display())))
}

/// A dumped coefficient (vakint's canonical Symbolica text, symbol `rustred::{}::d`) in the library's context.
fn dumped_coefficient(context: &CoefficientContext, text: &str) -> Coefficient {
    let plain = text.replace("rustred::{}::", "");
    parse_coefficient(context, &plain, ExactAlgebraLimits::default())
        .unwrap_or_else(|e| fail(format!("coefficient {text:?}: {e}")))
}

/// One dumped request: (loops, integrals, sums per presentation in the order of first appearance).
struct Dump {
    loops: usize,
    integrals: Vec<String>,
    label: String,
    units: Vec<(PresentationId, Sum)>,
}

fn read_dump(lib: &PLibrary, path: &str) -> Dump {
    let doc = read_json(Path::new(path));
    let schema = doc["schema"].as_str().unwrap_or("");
    if schema != "vakint.p-request.v1" {
        fail(format!(
            "{path}: schema {schema:?}, not vakint.p-request.v1"
        ));
    }
    if doc["library"]["identity"].as_str() != Some(lib.identity().as_str()) {
        fail(format!("{path}: dumped with another library identity"));
    }
    let context = lib.coefficient_context();
    let mut units: Vec<(PresentationId, Sum)> = Vec::new();
    for input in doc["inputs"]
        .as_array()
        .unwrap_or_else(|| fail(format!("{path}: no inputs")))
    {
        let id = PresentationId(
            input["presentation"]
                .as_u64()
                .unwrap_or_else(|| fail(format!("{path}: presentation"))) as u32,
        );
        let family = input["family"].as_str().unwrap_or("");
        if lib.presentation(id).family.name() != family {
            fail(format!(
                "{path}: presentation {} is not of the family {family}",
                id.0
            ));
        }
        let powers: Vec<i64> = input["powers"]
            .as_array()
            .unwrap_or_else(|| fail(format!("{path}: powers")))
            .iter()
            .map(|p| {
                p.as_i64()
                    .unwrap_or_else(|| fail(format!("{path}: a power")))
            })
            .collect();
        let key = IntegralKey::try_new(powers).unwrap_or_else(|e| fail(format!("{path}: key {e}")));
        let coefficient = dumped_coefficient(context, input["coefficient"].as_str().unwrap_or(""));
        match units.iter_mut().find(|(p, _)| *p == id) {
            Some((_, sum)) => sum.push((key, coefficient)),
            None => units.push((id, vec![(key, coefficient)])),
        }
    }
    Dump {
        loops: doc["loop_count"].as_u64().unwrap_or(0) as usize,
        integrals: doc["vakint_integrals"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        label: doc["label"].as_str().unwrap_or("").to_owned(),
        units,
    }
}

fn options(workers: usize, rows: Option<&str>) -> PSweepOptions {
    PSweepOptions {
        workers,
        certificate: true,
        directory: rows.map(PathBuf::from),
        trust_identity: rows.is_some(),
        ..PSweepOptions::default()
    }
}

/// vakint's `package_name`.
fn package_name(lib: &PLibrary, loops: usize, id: PresentationId, digest: &str) -> String {
    format!(
        "{loops}L-{}-{}",
        lib.presentation(id).family.name(),
        digest.get(..16).unwrap_or(digest)
    )
}

/// What vakint's `write_package` does for one unit (one presentation, one right-hand side per channel).
fn request(lib: &PLibrary, a: &[String]) {
    let campaign = Path::new(&a[0]);
    let workers: usize = a[1]
        .parse()
        .unwrap_or_else(|_| fail(format!("workers {:?}", a[1])));
    println!("dump\tpackage\tdigest\tloops\tpresentation\tkeys\testimate_core_hours\twritten");
    for path in &a[2..] {
        let dump = read_dump(lib, path);
        for (id, sum) in &dump.units {
            let rhs = vec![sum.clone()];
            let req = PSweepRequest {
                presentation: *id,
                rhs: &rhs,
                options: options(workers, None),
            };
            let digest = lib
                .sweep_digest(&req)
                .unwrap_or_else(|e| fail(format!("{path}: digest {e}")));
            let directory = campaign.join(package_name(lib, dump.loops, *id, &digest));
            let family = lib.presentation(*id).family.name().to_owned();
            let existing = std::fs::read(directory.join("demand.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<SweepDemand>(&b).ok())
                .map(|d| d.digest);
            let (estimate, written) = if existing.as_deref() == Some(digest.as_str())
                && directory.join("spec.json").is_file()
            {
                (
                    lib.sweep_estimate(&req)
                        .unwrap_or_else(|e| fail(format!("{path}: estimate {e}"))),
                    "kept",
                )
            } else {
                let package = lib
                    .sweep_write(&req, &directory, &format!("{}L {family}", dump.loops))
                    .unwrap_or_else(|e| fail(format!("{path}: sweep_write {e}")));
                let record = serde_json::json!({
                    "schema": "vakint.p-sweep-demand.v1",
                    "digest": package.digest,
                    "library": lib.identity(),
                    "loops": dump.loops,
                    "family": family,
                    "right_hand_sides": rhs.iter().map(Vec::len).collect::<Vec<_>>(),
                    "integrals": dump.integrals,
                    "estimated_core_hours": package.estimate.core_hours,
                });
                std::fs::write(
                    directory.join("vakint.json"),
                    serde_json::to_string_pretty(&record).unwrap(),
                )
                .unwrap_or_else(|e| fail(format!("vakint.json: {e}")));
                (package.estimate, "new")
            };
            println!(
                "{path}\t{}\t{digest}\t{}\tp{}\t{}\t{:.3}\t{written}",
                directory.display(),
                dump.loops,
                id.0,
                sum.len(),
                estimate.core_hours
            );
            eprintln!(
                "{{\"event\":\"package\",\"label\":{:?},\"digest\":\"{digest}\"}}",
                dump.label
            );
        }
    }
}

/// The package's presentation: the one of the family whose digest of the package's sums is the demand's.
fn package_presentation(
    lib: &PLibrary,
    family: &str,
    sums: &[Sum],
    digest: &str,
) -> PresentationId {
    for (index, presentation) in lib.presentations().iter().enumerate() {
        if presentation.family.name() != family {
            continue;
        }
        let id = PresentationId(index as u32);
        let req = PSweepRequest {
            presentation: id,
            rhs: sums,
            options: PSweepOptions::default(),
        };
        if lib.sweep_digest(&req).ok().as_deref() == Some(digest) {
            return id;
        }
    }
    fail(format!(
        "no presentation of the family {family} gives the digest {digest}"
    ))
}

struct Package {
    name: String,
    family: String,
    digest: String,
    sums: Vec<Sum>,
    id: PresentationId,
    /// The spec's `terminals` as written (absent: automatic).
    terminals: serde_json::Value,
}

fn read_package(lib: &PLibrary, dir: &str) -> Package {
    let path = Path::new(dir);
    let demand: SweepDemand = serde_json::from_value(read_json(&path.join("demand.json")))
        .unwrap_or_else(|e| fail(format!("{dir}/demand.json: {e}")));
    let spec: SweepSpec = serde_json::from_value(read_json(&path.join("spec.json")))
        .unwrap_or_else(|e| fail(format!("{dir}/spec.json: {e}")));
    if spec.demand.as_path() != Path::new("demand.json") {
        fail(format!(
            "{dir}: the spec names the demand {:?}",
            spec.demand
        ));
    }
    // vakint's packages name their family in vakint.json, merged packages in members.json.
    let record = ["vakint.json", "members.json"]
        .iter()
        .map(|name| path.join(name))
        .find(|file| file.is_file())
        .unwrap_or_else(|| fail(format!("{dir}: neither vakint.json nor members.json")));
    let family = read_json(&record)["family"]
        .as_str()
        .unwrap_or_else(|| fail(format!("{}: family", record.display())))
        .to_owned();
    let sums = demand
        .sums(lib.coefficient_context())
        .unwrap_or_else(|e| fail(format!("{dir}/demand.json: {e}")));
    let id = package_presentation(lib, &family, &sums, &demand.digest);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(dir)
        .to_owned();
    let terminals = read_json(&path.join("spec.json"))
        .get("terminals")
        .cloned()
        .unwrap_or(serde_json::json!("automatic"));
    Package {
        name,
        family,
        digest: demand.digest,
        sums,
        id,
        terminals,
    }
}

/// The terminals of the merged spec: those of the file ROWS_RUN_TERMINALS (a plan report or plan with a list `terminals`,
/// e.g. the box's), else the members' when they all name the same fixed list (vakint writes a stored basis' terminals
/// there), else none (automatic). The spec is not part of the demand's digest.
fn merged_terminals(packages: &[Package]) -> Option<(serde_json::Value, String)> {
    if let Ok(path) = std::env::var("ROWS_RUN_TERMINALS") {
        let list = read_json(Path::new(&path))["terminals"].clone();
        if !list
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(|t| t.is_array()))
        {
            fail(format!("{path}: no list of terminals"));
        }
        return Some((list, format!("file {path}")));
    }
    let first = &packages.first()?.terminals;
    (first.is_array() && packages.iter().all(|p| &p.terminals == first))
        .then(|| (first.clone(), "members".to_owned()))
}

fn merge(lib: &PLibrary, a: &[String]) {
    let out = Path::new(&a[0]);
    let workers: usize = a[1]
        .parse()
        .unwrap_or_else(|_| fail(format!("workers {:?}", a[1])));
    let sum_by = a[2].as_str();
    let mut packages: Vec<Package> = a[3..].iter().map(|dir| read_package(lib, dir)).collect();
    packages.sort_by(|x, y| x.name.cmp(&y.name));
    packages.dedup_by(|x, y| x.digest == y.digest);
    let id = packages
        .first()
        .map(|p| p.id)
        .unwrap_or_else(|| fail("no package".into()));
    if let Some(other) = packages.iter().find(|p| p.id != id) {
        fail(format!(
            "{} is of presentation {}, not {}",
            other.name, other.id.0, id.0
        ));
    }
    let context = lib.coefficient_context();
    let limits = ExactAlgebraLimits::default();
    let mut rhs: Vec<Sum> = Vec::new();
    let mut members = Vec::new();
    let mode;
    if sum_by == "-" {
        mode = "per-sum";
        for package in &packages {
            for (index, sum) in package.sums.iter().enumerate() {
                members.push(serde_json::json!({"rhs": rhs.len(), "package": package.name, "digest": package.digest, "sum": index}));
                rhs.push(sum.clone());
            }
        }
    } else {
        mode = "summed";
        let mut keys: BTreeMap<(String, usize), String> = BTreeMap::new();
        for line in std::fs::read_to_string(sum_by)
            .unwrap_or_else(|e| fail(format!("{sum_by}: {e}")))
            .lines()
        {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() != 3 {
                fail(format!(
                    "{sum_by}: line {line:?} is not <package> TAB <sum> TAB <key>"
                ));
            }
            let index: usize = cols[1]
                .parse()
                .unwrap_or_else(|_| fail(format!("{sum_by}: sum index {:?}", cols[1])));
            keys.insert((cols[0].to_owned(), index), cols[2].to_owned());
        }
        let mut by_key: BTreeMap<String, BTreeMap<Vec<i64>, (IntegralKey, Coefficient)>> =
            BTreeMap::new();
        let mut held: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
        for package in &packages {
            for (index, sum) in package.sums.iter().enumerate() {
                let key = keys.get(&(package.name.clone(), index)).unwrap_or_else(|| {
                    fail(format!("{sum_by}: no key for {} sum {index}", package.name))
                });
                let target = by_key.entry(key.clone()).or_default();
                for (k, c) in sum {
                    let entry = target
                        .entry(k.powers().to_vec())
                        .or_insert_with(|| (k.clone(), context.zero()));
                    entry.1 = context
                        .try_add(&entry.1, c, limits)
                        .unwrap_or_else(|e| fail(format!("add: {e}")));
                }
                held.entry(key.clone())
                    .or_default()
                    .push(serde_json::json!({"package": package.name, "digest": package.digest, "sum": index}));
            }
        }
        for (key, terms) in by_key {
            let sum: Sum = terms.into_values().filter(|(_, c)| !c.is_zero()).collect();
            members.push(serde_json::json!({"rhs": rhs.len(), "key": key, "parts": held[&key]}));
            rhs.push(sum);
        }
    }
    let req = PSweepRequest {
        presentation: id,
        rhs: &rhs,
        options: options(workers, None),
    };
    let label = format!("rows-run {} {} rhs ({mode})", packages[0].family, rhs.len());
    let package = lib
        .sweep_write(&req, out, &label)
        .unwrap_or_else(|e| fail(format!("sweep_write: {e}")));
    let fixed = merged_terminals(&packages);
    if let Some((list, from)) = &fixed {
        let path = out.join("spec.json");
        let mut spec = read_json(&path);
        spec["terminals"] = list.clone();
        std::fs::write(&path, serde_json::to_string_pretty(&spec).unwrap() + "\n")
            .unwrap_or_else(|e| fail(format!("{}: {e}", path.display())));
        eprintln!(
            "{{\"event\":\"terminals\",\"fixed\":{},\"from\":{from:?}}}",
            list.as_array().map_or(0, Vec::len)
        );
    }
    let keys: usize = rhs.iter().map(Vec::len).sum();
    let record = serde_json::json!({
        "schema": "rows-run.members.v1",
        "digest": package.digest,
        "library": lib.identity(),
        "presentation": id.0,
        "family": packages[0].family,
        "mode": mode,
        "packages": packages.len(),
        "right_hand_sides": rhs.len(),
        "terms": keys,
        "estimated_core_hours": package.estimate.core_hours,
        "estimated_values": package.estimate.values,
        "terminals": fixed.as_ref().map_or("automatic".to_owned(), |(list, from)| {
            format!("{} fixed ({from})", list.as_array().map_or(0, Vec::len))
        }),
        "members": members,
    });
    std::fs::write(
        out.join("members.json"),
        serde_json::to_string_pretty(&record).unwrap(),
    )
    .unwrap_or_else(|e| fail(format!("members.json: {e}")));
    println!(
        "merged {} packages into {} ({} right-hand sides, {mode}), digest {}, estimate {:.2} core-h, {} values",
        packages.len(),
        out.display(),
        rhs.len(),
        package.digest,
        package.estimate.core_hours,
        package.estimate.values
    );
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

fn read(lib: &PLibrary, a: &[String]) {
    let package = Path::new(&a[0]);
    let out = &a[1];
    let workers: usize = a[2]
        .parse()
        .unwrap_or_else(|_| fail(format!("workers {:?}", a[2])));
    let rows = (a[3] != "-").then_some(a[3].as_str());
    let (id, rhs) = match a.get(4) {
        Some(dump) => {
            let dump = read_dump(lib, dump);
            let (id, sum) = dump
                .units
                .into_iter()
                .next()
                .unwrap_or_else(|| fail("an empty dump".into()));
            (id, vec![sum])
        }
        None => {
            let p = read_package(lib, &a[0]);
            (p.id, p.sums)
        }
    };
    let req = PSweepRequest {
        presentation: id,
        rhs: &rhs,
        options: options(workers, rows),
    };
    match lib.sweep_read(&req, package) {
        Ok(Some(v)) => {
            for (i, r) in v.iter().enumerate() {
                std::fs::write(format!("{out}.{i}"), format_reduction(lib, r)).unwrap();
                // rows-run2: the digest RustRed's example p_request_run prints for a table reduction (blake3 of the Debug form of
                // every term, a separator, every nonzero condition), so that a sweep result can be compared with the tables.
                let mut hasher = blake3::Hasher::new();
                for term in &r.terms {
                    hasher.update(format!("{term:?}\n").as_bytes());
                }
                hasher.update(b"--conditions--\n");
                for condition in &r.nonzero_conditions {
                    hasher.update(format!("{condition:?}\n").as_bytes());
                }
                std::fs::write(
                    format!("{out}.{i}.terms_blake3"),
                    hasher.finalize().to_hex().to_string() + "\n",
                )
                .unwrap();
            }
            println!(
                "read {} sums of {} (digest {})",
                v.len(),
                package.display(),
                lib.sweep_digest(&req).unwrap_or_default()
            );
        }
        Ok(None) => {
            println!("no result yet in {}", package.display());
            std::process::exit(9)
        }
        Err(e) => fail(format!("{}: {e}", package.display())),
    }
}

/// rows-run2: the TABLES on a dumped request, as RustRed's example p_request_run reduces it (vakint's settings: sampled arithmetic
/// at five loops, the Ordered scheduler on THREADS threads, an in-memory step cache, onto the masters, uncovered keys refused,
/// staged route, no orbit routes), written in this tool's text format (OUT) and with p_request_run's digest (OUT.terms_blake3), so
/// that a sweep result read by `read` can be compared byte for byte.
fn tables(lib: &PLibrary, a: &[String]) {
    use rustred::propagator::library::{PReductionRequest, PUncoveredPolicy};
    use rustred::reduction::{
        ModularCommon, OrderedSchedulerOptions, OrderedWeightArithmetic, ReductionLimits,
        SampledOptions,
    };
    let dump = read_dump(lib, &a[0]);
    let out = &a[1];
    let threads: usize = a[2]
        .parse()
        .unwrap_or_else(|_| fail(format!("threads {:?}", a[2])));
    lib.set_route_canonicalization(false);
    let inputs: Vec<(PresentationId, IntegralKey, Coefficient)> = dump
        .units
        .iter()
        .flat_map(|(id, sum)| sum.iter().map(move |(k, c)| (*id, k.clone(), c.clone())))
        .collect();
    let common = ModularCommon {
        threads,
        ..Default::default()
    };
    let step_cache = rustred::reduction::OrderedStepCache::in_memory(
        lib.step_cache_binding().expect("a step cache binding"),
        Default::default(),
    );
    let t = Instant::now();
    let reduction = lib
        .reduce(PReductionRequest {
            inputs,
            arithmetic: OrderedWeightArithmetic::ModularSampled(common, SampledOptions::default()),
            scheduler: OrderedSchedulerOptions::with_threads(threads),
            step_cache: Some(step_cache),
            uncovered: PUncoveredPolicy::Reject,
            onto_masters: true,
            limits: ReductionLimits::default(),
            inspector: None,
        })
        .unwrap_or_else(|e| fail(format!("tables: {e}")));
    std::fs::write(out, format_reduction(lib, &reduction)).unwrap();
    let mut hasher = blake3::Hasher::new();
    for term in &reduction.terms {
        hasher.update(format!("{term:?}\n").as_bytes());
    }
    hasher.update(b"--conditions--\n");
    for condition in &reduction.nonzero_conditions {
        hasher.update(format!("{condition:?}\n").as_bytes());
    }
    std::fs::write(
        format!("{out}.terms_blake3"),
        hasher.finalize().to_hex().to_string() + "\n",
    )
    .unwrap();
    println!(
        "tables: {} terms, {} conditions, reduce {:.1} s",
        reduction.terms.len(),
        reduction.nonzero_conditions.len(),
        t.elapsed().as_secs_f64()
    );
}

/// rows-run2 (coordinator 2026-12-02T20:xxZ, the T241 remainders): ONE ROW LINE of a WEIGHTED request, made by the engine exactly as
/// the row store makes a terminal's row (`PLibrary::sweep_terminal` in sweep_terminals.rs: `reduce` with ModularPolynomial arithmetic on
/// one thread, the default scheduler, no step cache, uncovered keys RETAINED, onto the masters) but with several weighted inputs, and
/// written in the store's own line format (`Row` + `\t` + the first 16 hex of blake3 of the JSON text: terminal, dimension, terms
/// {basis unit | {master: name} | {residual: {id, node, key}}, tag, coefficient '(num)/(den)'}, conditions, outside).
///   rows_run rowline LIB INPUTS TARGET OUT
/// INPUTS: blowup1's reduce-file format, one input per line 'p<presentation>:<powers> TAB <numerator> TAB <denominator>', polynomials in d
/// as space-separated 'power:integer'. TARGET: the comma-separated powers written as the row's terminal (the key whose remainder this is;
/// the row is then kept in a remainder store, see compose_rows.py). OUT: appended (a newline first when OUT does not end in one).
/// A retained terminal (an id that means nothing elsewhere) refuses the line, as Row::of does.
fn rowline(lib: &PLibrary, a: &[String]) {
    use rustred::propagator::library::{PReductionRequest, PUncoveredPolicy};
    use rustred::reduction::{
        ModularCommon, OrderedSchedulerOptions, OrderedWeightArithmetic, PolynomialOptions,
        ReductionLimits,
    };
    let context = lib.coefficient_context();
    let poly = |s: &str| -> String {
        let mut out = String::new();
        for term in s.split_whitespace() {
            let (p, c) = term
                .split_once(':')
                .unwrap_or_else(|| fail(format!("term {term:?} is not power:integer")));
            let p: u32 = p.parse().unwrap_or_else(|_| fail(format!("power {p:?}")));
            let c: i128 = c.parse().unwrap_or_else(|_| fail(format!("integer {c:?}")));
            out.push_str(&format!(
                "{}{}*d^{}",
                if c < 0 { "-" } else { "+" },
                c.unsigned_abs(),
                p
            ));
        }
        if out.is_empty() { "0".into() } else { out }
    };
    let mut inputs: Vec<(PresentationId, IntegralKey, Coefficient)> = Vec::new();
    for line in std::fs::read_to_string(&a[0])
        .unwrap_or_else(|e| fail(format!("{}: {e}", a[0])))
        .lines()
    {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 3 {
            fail(format!("input line {line:?}: 3 fields needed"));
        }
        let (pres, powers) = f[0]
            .trim_start_matches('p')
            .split_once(':')
            .unwrap_or_else(|| fail(format!("key {:?}", f[0])));
        let pres = PresentationId(
            pres.parse()
                .unwrap_or_else(|_| fail(format!("presentation {pres:?}"))),
        );
        let powers: Vec<i64> = powers
            .split(',')
            .map(|x| {
                x.trim()
                    .parse()
                    .unwrap_or_else(|_| fail(format!("power {x:?}")))
            })
            .collect();
        let text = format!("({})/({})", poly(f[1]), poly(f[2]));
        let coefficient = parse_coefficient(context, &text, ExactAlgebraLimits::default())
            .unwrap_or_else(|e| fail(format!("coefficient {text:?}: {e}")));
        let key = IntegralKey::try_new(powers).unwrap_or_else(|e| fail(format!("input key: {e}")));
        inputs.push((pres, key, coefficient));
    }
    let target: Vec<i64> = a[1]
        .split(',')
        .map(|x| {
            x.trim()
                .parse()
                .unwrap_or_else(|_| fail(format!("target power {x:?}")))
        })
        .collect();
    let t = Instant::now();
    let reduction = lib
        .reduce(PReductionRequest {
            inputs,
            arithmetic: OrderedWeightArithmetic::ModularPolynomial(
                ModularCommon {
                    threads: 1,
                    ..ModularCommon::default()
                },
                PolynomialOptions::default(),
            ),
            scheduler: OrderedSchedulerOptions::default(),
            step_cache: None,
            uncovered: PUncoveredPolicy::Retain,
            onto_masters: true,
            limits: ReductionLimits::default(),
            inspector: None,
        })
        .unwrap_or_else(|e| fail(format!("rowline: {e}")));
    let frac = |c: &Coefficient| format!("({})/({})", c.numerator, c.denominator);
    let mut terms = Vec::new();
    for term in &reduction.terms {
        let basis = match &term.basis {
            PBasis::Unit => serde_json::json!("unit"),
            PBasis::Master(name) => serde_json::json!({ "master": name }),
            PBasis::Residual(id) => match lib.residual_terminal(*id) {
                Ok(Some(r)) if r.retained.is_none() => {
                    serde_json::json!({ "residual": { "id": id.0, "node": r.node, "key": r.key.powers() } })
                }
                _ => fail(format!(
                    "rowline: the terminal {} is retained or unknown: no row line (as Row::of)",
                    id.0
                )),
            },
        };
        terms.push(serde_json::json!({ "basis": basis, "tag": term.tag.exponents(), "coefficient": frac(&term.coefficient) }));
    }
    let row = serde_json::json!({
        "terminal": target,
        "dimension": reduction.dimension,
        "terms": terms,
        "conditions": reduction.nonzero_conditions.iter().map(|c| frac(c)).collect::<Vec<_>>(),
        "outside": reduction.outside_certified.iter().map(|k| serde_json::json!([k.node, k.presentation.0, k.powers])).collect::<Vec<_>>(),
    });
    let text = serde_json::to_string(&row).unwrap();
    let sum = blake3::hash(text.as_bytes()).to_hex()[..16].to_string();
    let out = &a[2];
    let need_nl = std::fs::read(out)
        .map(|b| !b.is_empty() && *b.last().unwrap() != b'\n')
        .unwrap_or(false);
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(out)
        .unwrap_or_else(|e| fail(format!("{out}: {e}")));
    use std::io::Write;
    if need_nl {
        f.write_all(b"\n").unwrap();
    }
    f.write_all(format!("{text}\t{sum}\n").as_bytes()).unwrap();
    println!(
        "rowline: {} terms, {} conditions, {} outside, reduce {:.1} s -> {out} ({sum})",
        reduction.terms.len(),
        reduction.nonzero_conditions.len(),
        reduction.outside_certified.len(),
        t.elapsed().as_secs_f64()
    );
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let t = Instant::now();
    if a.first().map(String::as_str) == Some("tables")
        && std::env::var_os("RUSTRED_P_ROUTE_STAGED").is_none_or(|v| v.is_empty())
    {
        // vakint's route switch, as p_request_run: staged transport unless set. SAFETY: before any other thread exists.
        unsafe { std::env::set_var("RUSTRED_P_ROUTE_STAGED", "1") };
    }
    if a.first().map(String::as_str) == Some("cmp") {
        let x = std::fs::read_to_string(&a[1]).unwrap();
        let y = std::fs::read_to_string(&a[2]).unwrap();
        if x == y {
            println!("EQUAL, byte-identical ({} terms)", x.lines().count());
            return;
        }
        let mut xl: Vec<&str> = x.lines().collect();
        let mut yl: Vec<&str> = y.lines().collect();
        xl.sort();
        yl.sort();
        if xl == yl {
            println!("EQUAL as sets of terms ({} terms; order differs)", xl.len());
            return;
        }
        let xs: std::collections::BTreeSet<&str> = x.lines().collect();
        let ys: std::collections::BTreeSet<&str> = y.lines().collect();
        println!(
            "DIFFERENT: {} / {} terms; only first {}, only second {}",
            xs.len(),
            ys.len(),
            xs.difference(&ys).count(),
            ys.difference(&xs).count()
        );
        std::process::exit(1);
    }
    if a.len() < 2 {
        eprintln!("usage: rows_run request|merge|read|cmp ... (see the header of rows_run.rs)");
        std::process::exit(2);
    }
    let lib = library(&a[1]);
    match a[0].as_str() {
        "request" if a.len() >= 5 => request(&lib, &a[2..]),
        "merge" if a.len() >= 6 => merge(&lib, &a[2..]),
        "read" if a.len() >= 6 => read(&lib, &a[2..]),
        "tables" if a.len() >= 5 => tables(&lib, &a[2..]),
        "rowline" if a.len() >= 5 => rowline(&lib, &a[2..]),
        other => {
            eprintln!(
                "rows_run: {other}: wrong command or arguments (see the header of rows_run.rs)"
            );
            std::process::exit(2)
        }
    }
    end(&a[0], t, "");
}
