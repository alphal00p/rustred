//! `rustred p-batch plan | run | check` (owner: pbatch1, B5; WS/notes/pbatch1/FORMAT.md §8): the route (B) runner.
//!
//! ```text
//! rustred p-batch plan  <library dir> <pool.json> [--max-rhs K] [--max-keys N] [--mode across|within] [--work DIR]
//!     one pretty-printed JSON object per call (`call`, `loops`, `rhs`, `union_keys`, `input_pairs`, `rhs_digests`,
//!     `pending_rhs`, `resident_floor_bytes`, `heavy`, `spill_bytes`, `core_seconds_estimate`; the last four null until
//!     measured), then one summary object. Call ids are fixed by pool.json, the options and the binary, whatever the
//!     spool holds. Nothing is reduced or written.
//! rustred p-batch run   <library dir> <pool.json> [--calls ID,ID,...] [--max-rhs K] [--max-keys N]
//!                       [--mode across|within] [--work DIR] [--spill-dir DIR] [--memory-gb B] [--node-class NAME]
//!     [--chunk-keys N]
//!     with --calls (decimal ids, comma-separated): reduces those calls' right-hand sides without a spool entry into the
//!     spool and writes NO outcome. Without --calls: reduces every right-hand side still missing, then writes the
//!     outcomes (a new outcome-<k>/ with stats.json and result.rpb or error.json) of every contribution without a result
//!     and without a deterministic refusal in its highest outcome. Run at most one such assembling run per pool at a
//!     time, after the --calls jobs of that pool have ended. One core per call.
//! rustred p-batch check <library dir> <package dir>
//!     re-verifies the package's outcomes against its contribution (reading rule, digests, echoes, terms digests).
//! ```
//! Exit codes. Every verb: 2 a usage or input error, message on stderr, empty stdout: an unknown verb or option, an
//! option that is not the verb's (`--calls`, `--spill-dir`, `--memory-gb`, `--node-class` are `run`'s; `check` takes
//! none), an argument that is not UTF-8, a value that does not parse, `--memory-gb` not a finite number of at least
//! 1/1024 GiB (0, negative, nan, inf, a subnormal), a `--calls` id the plan does not have, a pool.json (plan, run) or
//! package directory (check) that is not there.
//! run: 0 every contribution of the pool has a result (assembling run) / the listed calls are in the spool (--calls);
//! 3 some contributions are refused (their error.json); 4 a storage stop (nothing written for the running call, while
//! the call's earlier complete entries stay; rerun), a contribution still without an outcome, or (--calls) a listed
//! call stopped by a resource limit (no spool entry; rerun it); 6 a refusal of the run, with no error.json anywhere:
//! a malformed engine switch (checked before anything is read or written), the library, the pool or a contribution
//! refused, a package in an INTEGRITY state, a spool `.e` that fails its content check when it is read, a `.r` and a
//! `.e` for one right-hand side or two different `.e` refusals of it, a binary without an owner arity the library
//! needs, or a binary built from a dirty or unknown tree.
//! plan: 0, or 6 as run (the engine switches, the library, the pool, the arities).
//! check: 0 the highest outcome is a verified result.rpb; 3 it is an error.json; 4 MISSING (no outcome, or an empty
//! highest one); 1 any fault (integrity: two files in one outcome, a result followed by a higher outcome, a result or
//! error without its stats.json, a stats.json that does not list the result's right-hand sides in order, a digest or
//! echo mismatch); 6 the library was refused.
//! `--memory-gb B` bounds every call of `run` (chunk1's chunked call, guards of a split result Sorted, split=1 and the
//! cut recorded) and is echoed in error.json with `--chunk-keys` and `--node-class`; without it, chunking stays off whatever
//! `RUSTRED_P_CHUNK_*` say. Fit-first (batch 5, the engine's default, `PChunking::with_bound_gib`): a call that fits
//! under B runs UNSPLIT (its result is the unbounded run's, split=0); only a call that hits B is split. `--chunk-keys N`
//! (with `--memory-gb`) cuts every call into chunks of at most N keys instead, as `--memory-gb` alone did before batch 5
//! with N = 4096. `--spill-dir` sets the trace spill directory of this process (before anything is loaded).
//! A relative `work` of pool.json is relative to pool.json's directory; `--work` to the current directory.
//! The library is loaded with the content check `present` (a recorded `p-content.json` is verified against the package's
//! files; `RUSTRED_P_CHECK_CONTENT=require` also refuses a package without one): a mismatch refuses the run, exit 6.
//! `RUSTRED_P_CHECK_CONTENT=off` (or `0`, or empty) is not applied here: one stderr line per process says so.
//! The library's content digest (pool.json `library.content_digest`, every header's `content`) is the one its
//! `p-content.json` records; a package without that file gets it computed from its files with the same definition
//! (`rustred p-content`, version 1) once per process at the first use, announced by one stderr line (batch 5, Tier A).
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustred::propagator::batch::{
    CONTRIBUTION_FILE, ERROR_FILE, PBatchErrorReason, RESULT_FILE, STATS_FILE, batch_read_error,
    batch_read_pool, batch_read_stats,
};
use rustred::propagator::batch_run::{
    PBatchMode, PBatchPlan, PBatchRunOptions, batch_is_integrity_stop, batch_is_refusal_stop,
};
use rustred::propagator::chunking::{PChunkGuards, PChunking};
use rustred::propagator::library::PLibrary;

use super::super::error::CliError;
use crate::propagator::{
    P_CONTENT_CHECK_ENV, PContentCheck, PLibraryOptions, PLibrarySource, load_p_library_checked,
};

/// The commit this binary was built from (build.rs) and whether tracked files differed from it.
const BUILD_COMMIT: &str = env!("RUSTRED_BUILD_COMMIT");
const BUILD_DIRTY: &str = env!("RUSTRED_BUILD_DIRTY");

struct Arguments {
    action: String,
    library: PathBuf,
    target: PathBuf,
    calls: Option<BTreeSet<u64>>,
    max_rhs: usize,
    max_keys: Option<usize>,
    mode: PBatchMode,
    work: Option<PathBuf>,
    spill_dir: Option<PathBuf>,
    memory_gb: Option<f64>,
    chunk_keys: Option<usize>,
    node_class: Option<String>,
}

/// The smallest `--memory-gb` (GiB): 1 MiB.
const MIN_MEMORY_GB: f64 = 1.0 / 1024.0;

fn usage(detail: impl Into<String>) -> CliError {
    CliError::Input(format!(
        "rustred p-batch: {} (usage: p-batch plan|run|check <library dir> <pool.json | package dir> [options])",
        detail.into()
    ))
}

fn parse(arguments: Vec<OsString>) -> Result<Arguments, CliError> {
    let mut words = arguments.into_iter().map(|word| {
        word.into_string()
            .map_err(|_| usage("an argument is not UTF-8"))
    });
    fn take(
        words: &mut impl Iterator<Item = Result<String, CliError>>,
        what: &str,
    ) -> Result<String, CliError> {
        words
            .next()
            .ok_or_else(|| usage(format!("missing {what}")))?
    }
    let mut next = |what: &str| take(&mut words, what);
    let action = next("the action")?;
    if !matches!(action.as_str(), "plan" | "run" | "check") {
        return Err(usage(format!("unknown action '{action}'")));
    }
    let library = PathBuf::from(next("the library directory")?);
    let target = PathBuf::from(next("the pool or package")?);
    let mut parsed = Arguments {
        action,
        library,
        target,
        calls: None,
        max_rhs: 16,
        max_keys: None,
        mode: PBatchMode::Across,
        work: None,
        spill_dir: None,
        memory_gb: None,
        chunk_keys: None,
        node_class: None,
    };
    // Batch 5 PB-5 (R4-N11): the end of the arguments ends the options; a word that is not UTF-8 is an input error
    // (it used to end the options silently, so `--calls 3` after it was dropped and the job became an assembling run).
    while let Some(flag) = words.next() {
        let flag = flag?;
        let mut value = || take(&mut words, &format!("the value of {flag}"));
        // PB-5: an option of `run` alone is refused by `plan`; `check` takes no option (they were accepted and ignored).
        let run_only = matches!(
            flag.as_str(),
            "--calls" | "--spill-dir" | "--memory-gb" | "--chunk-keys" | "--node-class"
        );
        if parsed.action == "check" || (run_only && parsed.action != "run") {
            return Err(usage(format!(
                "{flag} is not an option of {}",
                parsed.action
            )));
        }
        match flag.as_str() {
            "--calls" => {
                let list = value()?;
                parsed.calls = Some(
                    list.split(',')
                        .map(|id| id.parse().map_err(|_| usage(format!("--calls '{list}'"))))
                        .collect::<Result<_, _>>()?,
                );
            }
            "--max-rhs" => parsed.max_rhs = value()?.parse().map_err(|_| usage("--max-rhs"))?,
            "--max-keys" => {
                parsed.max_keys = Some(value()?.parse().map_err(|_| usage("--max-keys"))?);
            }
            "--mode" => {
                parsed.mode = match value()?.as_str() {
                    "across" => PBatchMode::Across,
                    "within" => PBatchMode::Within,
                    other => return Err(usage(format!("--mode '{other}'"))),
                };
            }
            "--work" => parsed.work = Some(PathBuf::from(value()?)),
            "--spill-dir" => parsed.spill_dir = Some(PathBuf::from(value()?)),
            "--memory-gb" => {
                // Review R4-N5: a bound is a finite number of GiB (0, negative, nan, inf: exit 2). Batch 5 PB-5: at
                // least MIN_MEMORY_GB, so a subnormal such as 1e-320 (above 0) no longer gives a 1-byte bound.
                let bound: f64 = value()?.parse().map_err(|_| usage("--memory-gb"))?;
                if !(bound.is_finite() && bound >= MIN_MEMORY_GB) {
                    return Err(usage(format!(
                        "--memory-gb {bound}: a finite number of GiB, at least {MIN_MEMORY_GB}"
                    )));
                }
                parsed.memory_gb = Some(bound);
            }
            // Batch 5 Tier A (fit-first): `--chunk-keys N` forces chunks of at most N keys under `--memory-gb`.
            "--chunk-keys" => {
                let keys: usize = value()?.parse().map_err(|_| usage("--chunk-keys"))?;
                if keys == 0 {
                    return Err(usage("--chunk-keys 0: a number of keys of at least 1"));
                }
                parsed.chunk_keys = Some(keys);
            }
            "--node-class" => parsed.node_class = Some(value()?),
            other => return Err(usage(format!("unknown option '{other}'"))),
        }
    }
    if parsed.chunk_keys.is_some() && parsed.memory_gb.is_none() {
        return Err(usage(
            "--chunk-keys needs --memory-gb (it cuts the calls that bound)",
        ));
    }
    Ok(parsed)
}

fn refuse(detail: impl std::fmt::Display) -> ! {
    eprintln!("rustred p-batch: {detail}");
    std::process::exit(6);
}

fn load(directory: &Path) -> Arc<PLibrary> {
    // Batch 5 EN-5 (R4-N10): the content digest keys the spool and binds every result, so p-batch VERIFIES a recorded
    // p-content.json against the package's files at load (`present`), whatever RUSTRED_P_CHECK_CONTENT says, unless it asks
    // for more (`require`: a package without the file is refused too); a malformed value is refused. Measured: +10-12 s per
    // load of a five-loop library (0.3-0.8 % of a single five-loop call). A package without the file gets its digest
    // computed from the files (Tier A), which is a verification by construction.
    let check = match PContentCheck::from_env() {
        Ok(PContentCheck::Off) => {
            // Batch 5 (C12): a valid value that this path does not apply says so, once per process, on stderr (the
            // precedent af1164a9f, "rustred resume: ... not applied"); refusals are for malformed values only.
            if let Some(note) =
                content_check_off_not_applied(std::env::var(P_CONTENT_CHECK_ENV).ok())
            {
                eprintln!("{note}");
            }
            PContentCheck::WhenPresent
        }
        Ok(check) => check,
        Err(error) => refuse(format!("the content check: {error}")),
    };
    // The descent certificate is the package's (checked when it was gated); the runner loads like a reduce job.
    match load_p_library_checked(
        PLibrarySource::Directory(directory.to_path_buf()),
        &PLibraryOptions {
            verify_descent: false,
        },
        check,
    ) {
        Ok(library) => {
            // Review B1: chunk1's chunking stays off whatever RUSTRED_P_CHUNK_* say, until gate 2 bounds the calls
            // with --memory-gb and takes `split` from the chunk report (a split result must never be written with
            // split=0).
            library.set_chunking(None);
            library
        }
        Err(error) => refuse(format!(
            "the package {} was refused at load: {error}",
            directory.display()
        )),
    }
}

/// Batch 5 (C12): the stderr line of `load` when RUSTRED_P_CHECK_CONTENT is SET to a value meaning off (`off`, `0` or
/// empty; `value` = the variable as set, `None` when unset): p-batch verifies anyway, so the setting is not applied.
/// Nothing when the variable is unset (`present` and `require` are applied and never reach here).
fn content_check_off_not_applied(value: Option<String>) -> Option<String> {
    value.map(|value| {
        format!(
            "rustred p-batch: {P_CONTENT_CHECK_ENV}={value} not applied: p-batch verifies a recorded p-content.json at \
             load (present); `require` also refuses a package without one"
        )
    })
}

/// The sha256 of the running program's file (bound in every result and spool entry, F8), taken at the start of `plan`
/// and `run`, before the library load (batch 5 PB-8, R4-N9). The program is the file this function's code was mapped
/// from (`/proc/self/maps`), never argv[0]: started directly that is `/proc/self/exe`, read through the link so that the
/// inode that RUNS is hashed even if its path was replaced; started through an explicit loader
/// (`ld-linux-x86-64.so.2 --library-path <glibc> [--argv0 <name>] <path>/rustred`, as on the cluster with a shipped
/// glibc) it is the mapped program, read through `/proc/self/map_files/<range>` when the kernel allows it, else by the
/// path the mapping names. `--argv0` cannot name another file.
fn binary_sha256() -> String {
    let address = binary_sha256 as *const () as usize;
    let maps = std::fs::read_to_string("/proc/self/maps")
        .unwrap_or_else(|error| refuse(format!("own binary: /proc/self/maps: {error}")));
    let (range, path) = maps
        .lines()
        .find_map(|line| {
            let range = line.split_whitespace().next()?;
            let (start, end) = range.split_once('-')?;
            let (start, end) = (
                usize::from_str_radix(start, 16).ok()?,
                usize::from_str_radix(end, 16).ok()?,
            );
            if !(start <= address && address < end) {
                return None;
            }
            // address perms offset dev inode path (the path may hold spaces; a replaced file ends " (deleted)").
            let mut rest = line;
            for _ in 0..5 {
                rest = rest.trim_start().split_once(' ')?.1;
            }
            Some((range.to_owned(), rest.trim_start().to_owned()))
        })
        .unwrap_or_else(|| refuse("own binary: this program's code is in no file mapping"));
    let exe = std::fs::read_link("/proc/self/exe").ok();
    let bytes = if exe.as_deref() == Some(Path::new(&path)) {
        std::fs::read("/proc/self/exe")
    } else {
        std::fs::read(format!("/proc/self/map_files/{range}")).or_else(|_| {
            let path = path.strip_suffix(" (deleted)").unwrap_or(&path);
            std::fs::read(path)
        })
    }
    .unwrap_or_else(|error| refuse(format!("own binary {path}: {error}")));
    rustred::propagator::relation_entries::sha256_hex(&bytes)
}

fn pretty(value: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
    );
}

/// The `outcome-<k>` directories of a package by k (`*.tmp.*` files are never looked at). Batch 5 PB-11: the runner's
/// own reading ([`rustred::propagator::batch_run::batch_outcomes`]): a name like `outcome-+1` or `outcome-01` is an
/// integrity fault, never a second name of outcome 1.
fn outcomes(package: &Path) -> Result<BTreeMap<u64, PathBuf>, String> {
    rustred::propagator::batch_run::batch_outcomes(package).map_err(|error| error.to_string())
}

/// The state of a package by FORMAT.md §1's reading rule: `Ok(Some(true))` result, `Ok(Some(false))` refused,
/// `Ok(None)` MISSING, `Err` an integrity fault.
fn package_state(package: &Path) -> Result<Option<bool>, String> {
    let outcomes = outcomes(package)?;
    let mut result_at = None;
    for (&k, outcome) in &outcomes {
        let (result, error) = (
            outcome.join(RESULT_FILE).exists(),
            outcome.join(ERROR_FILE).exists(),
        );
        if result && error {
            return Err(format!(
                "{} holds result.rpb AND error.json",
                outcome.display()
            ));
        }
        // The runner writes stats.json first: a result or refusal without it is not its doing.
        if (result || error) && !outcome.join(STATS_FILE).exists() {
            return Err(format!(
                "{} holds an outcome without stats.json",
                outcome.display()
            ));
        }
        if result_at.is_some() {
            return Err(format!("a result.rpb is followed by {}", outcome.display()));
        }
        if result {
            result_at = Some(k);
        }
    }
    let Some(highest) = outcomes.values().next_back() else {
        return Ok(None);
    };
    if highest.join(RESULT_FILE).exists() {
        Ok(Some(true))
    } else if highest.join(ERROR_FILE).exists() {
        Ok(Some(false))
    } else {
        Ok(None)
    }
}

pub(super) fn run(arguments: Vec<OsString>) -> Result<(), CliError> {
    // Gate 2 (FORMAT copy c §8): a usage or input error of plan, run or check exits 2 (message on stderr, empty
    // stdout), never 4 (which a driver reads as MISSING / rerun safe).
    let arguments = parse(arguments).unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(2)
    });
    // Batch 5 PB-5 (R4-N11): a pool.json (plan, run) or package directory (check) that is not there is an input
    // error, exit 2 (a missing pool.json exited 6, a missing package 1).
    let (present, what) = if arguments.action == "check" {
        (arguments.target.is_dir(), "the package directory")
    } else {
        (arguments.target.is_file(), "the pool file")
    };
    if !present {
        eprintln!(
            "rustred p-batch: {what} {} does not exist",
            arguments.target.display()
        );
        std::process::exit(2);
    }
    // Batch 5 PB-10 (R-N11): `--spill-dir` is set first, before the library load can start a thread of this process
    // (a set_var concurrent with a getenv of another thread is undefined behaviour).
    if let Some(directory) = &arguments.spill_dir {
        // SAFETY: no thread of this process has been started yet: nothing is loaded or run before this point.
        unsafe { std::env::set_var("RUSTRED_TRACE_SPILL_DIR", directory) };
    }
    if arguments.action == "check" {
        return check(&arguments);
    }
    // Batch 5 PB-8 (R4-N9): the binary is hashed BEFORE the library load (minutes on a five-loop library), so a file
    // replaced meanwhile cannot lend its hash to this program's results.
    let runner_sha256 = binary_sha256();
    // Review R4-N2: a malformed engine switch refuses plan and run before anything is read or written (exit 6), never
    // a deterministic refusal of every right-hand side.
    if let Err(error) = rustred::reduction::ModularCommon::check_replay_environment() {
        refuse(format!("a malformed engine switch: {error}"));
    }
    let library = load(&arguments.library);
    // Gate 2 part 3: `--memory-gb B` bounds every call of `run` (chunk1's chunked call; the guards of a result summed
    // from several chunks in Sorted order, written with split=1 and its cut). Without it chunking stays off.
    if arguments.action == "run"
        && let Some(bound) = arguments.memory_gb
    {
        let mut chunking = PChunking {
            guards: PChunkGuards::Sorted,
            ..PChunking::with_bound_gib(bound)
        };
        // Batch 5 (fit-first lives in the engine's default, chunk1): `--chunk-keys N` caps the chunks at N keys instead
        // (N = 4096 = the split every call above 4,096 keys got before batch 5).
        if let Some(keys) = arguments.chunk_keys {
            chunking.max_keys = keys;
        }
        library.set_chunking(Some(chunking));
    } else {
        // chunk1 (batch 4), review C L5: without --memory-gb chunking stays off; say so once when the environment asks
        // for it (never under --memory-gb, where chunking is on).
        let set: Vec<String> = std::env::vars_os()
            .filter_map(|(name, _)| name.into_string().ok())
            .filter(|name| name.starts_with("RUSTRED_P_CHUNK_"))
            .collect();
        if !set.is_empty() {
            eprintln!(
                "rustred p-batch: chunking stays off in the runner (gate 2 bounds calls with --memory-gb); ignored: {}",
                set.join(", ")
            );
        }
    }
    let pool = batch_read_pool(&arguments.target).unwrap_or_else(|error| refuse(error));
    let root = arguments
        .target
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let options = PBatchRunOptions {
        max_rhs: arguments.max_rhs,
        max_keys: arguments.max_keys,
        mode: arguments.mode,
        runner: BUILD_COMMIT.to_owned(),
        runner_sha256,
        // Batch 5 PB-9 (R-N15b): a relative `work` of pool.json is pool.json's directory's, as its contributions
        // are (it resolved against the process's current directory, so jobs started elsewhere used other spools).
        work: arguments.work.clone().unwrap_or_else(|| {
            let work = PathBuf::from(&pool.work);
            if work.is_relative() {
                root.join(work)
            } else {
                work
            }
        }),
        node_class: arguments.node_class.clone(),
        memory_gb: arguments.memory_gb,
        chunk_keys: arguments.chunk_keys,
    };
    let plan = library
        .batch_plan(&pool, &root, &options)
        .unwrap_or_else(|error| refuse(format!("the pool was refused: {error}")));
    if arguments.action == "plan" {
        print_plan(&library, &plan, &options);
        return Ok(());
    }
    // Review N3: a listed call id that the plan does not have is an input error (exit 2), not a silent success.
    if let Some(ids) = &arguments.calls {
        let known: BTreeSet<u64> = plan.calls.iter().map(|call| call.id).collect();
        let unknown: Vec<&u64> = ids.iter().filter(|id| !known.contains(id)).collect();
        if !unknown.is_empty() {
            eprintln!(
                "rustred p-batch: --calls names ids {unknown:?} that the plan does not have (it has 0..{})",
                plan.calls.len()
            );
            std::process::exit(2);
        }
    }
    if BUILD_DIRTY != "0" || BUILD_COMMIT.len() != 40 {
        refuse(
            "this binary was built from a dirty or unknown tree: route (B) needs a clean commit (F8)",
        );
    }
    // Review N10: a package in an INTEGRITY state stops the run before anything is written (not after it).
    for directory in &plan.directories {
        if let Err(fault) = package_state(directory) {
            refuse(format!("integrity: {}: {fault}", directory.display()));
        }
    }
    let report = match library.batch_run(&plan, arguments.calls.as_ref(), &options) {
        Ok(report) => report,
        Err(error) => {
            // FORMAT copy c §8: a `.r` beside a `.e`, or a changed `.e`: an integrity stop (exit 6).
            // Review N2 / D-Nd: a refusal of the run (a binary without an arity the library needs, a backstop): exit 6.
            if batch_is_integrity_stop(&error) || batch_is_refusal_stop(&error) {
                refuse(error);
            }
            eprintln!("rustred p-batch: storage stop: {error}");
            std::process::exit(4);
        }
    };
    let assembling = arguments.calls.is_none();
    let (mut results, mut refused, mut missing) = (0usize, 0usize, 0usize);
    if assembling {
        for directory in &plan.directories {
            match package_state(directory) {
                Ok(Some(true)) => results += 1,
                Ok(Some(false)) => refused += 1,
                Ok(None) => missing += 1,
                Err(fault) => refuse(format!("integrity: {fault}")),
            }
        }
    }
    pretty(
        &serde_json::json!({"pool": plan.pool_digest, "assembling": assembling,
        "calls_run": report.calls.len(), "resource_stops": report.resource_stops,
        "written_results": report.results.len(),
        "written_refusals": report.refused.len(), "results": results, "refused": refused, "missing": missing,
        "runner": options.runner, "runner_sha256": options.runner_sha256}),
    );
    if refused > 0 {
        std::process::exit(3);
    }
    // A listed call stopped by a resource limit left no spool entry: rerun it (larger bound or node class).
    if missing > 0 || (!assembling && report.resource_stops > 0) {
        std::process::exit(4);
    }
    Ok(())
}

fn print_plan(library: &PLibrary, plan: &PBatchPlan, options: &PBatchRunOptions) {
    for call in &plan.calls {
        let digests: Vec<&str> = call
            .rhs
            .iter()
            .map(|&r| plan.rhs[r].rhs_digest.as_str())
            .collect();
        pretty(
            &serde_json::json!({"call": call.id, "loops": call.loops, "rhs": call.rhs.len(),
            "union_keys": call.union_keys, "input_pairs": call.input_pairs, "rhs_digests": digests,
            "pending_rhs": library.batch_pending(plan, call, options).len(),
            "resident_floor_bytes": null, "heavy": null, "spill_bytes": null, "core_seconds_estimate": null}),
        );
    }
    pretty(
        &serde_json::json!({"pool": plan.pool_digest, "contributions": plan.contributions.len(),
        "distinct_rhs": plan.rhs.len(), "calls": plan.calls.len(), "runner": options.runner,
        "runner_sha256": options.runner_sha256, "dirty": BUILD_DIRTY != "0"}),
    );
}

/// `check`'s exit for a fault (status 1).
fn fault(package: &Path, detail: String) -> ! {
    eprintln!("rustred p-batch check: {}: {detail}", package.display());
    std::process::exit(1);
}

fn check(arguments: &Arguments) -> Result<(), CliError> {
    let library = load(&arguments.library);
    let package = &arguments.target;
    let (contribution, digest) = library
        .batch_read_contribution(&package.join(CONTRIBUTION_FILE))
        .unwrap_or_else(|error| fault(package, format!("contribution: {error}")));
    let state = package_state(package)
        .unwrap_or_else(|problem| fault(package, format!("integrity: {problem}")));
    let Some(highest) = outcomes(package)
        .unwrap_or_else(|problem| fault(package, format!("integrity: {problem}")))
        .into_values()
        .next_back()
    else {
        eprintln!(
            "rustred p-batch check: {}: no outcome (MISSING)",
            package.display()
        );
        std::process::exit(4);
    };
    match state {
        None => {
            eprintln!(
                "rustred p-batch check: {}: empty highest outcome (MISSING)",
                package.display()
            );
            std::process::exit(4);
        }
        Some(false) => {
            let error = batch_read_error(&highest.join(ERROR_FILE))
                .unwrap_or_else(|error| fault(package, format!("error.json: {error}")));
            if error.contribution != digest {
                fault(
                    package,
                    format!("error.json names contribution {}", error.contribution),
                );
            }
            if !contribution.rhs.iter().any(|rhs| rhs.tag == error.rhs.tag) {
                fault(
                    package,
                    format!(
                        "error.json names tag '{}', not of this contribution",
                        error.rhs.tag
                    ),
                );
            }
            pretty(
                &serde_json::json!({"contribution": digest, "outcome": "refused",
                "reason": error.reason, "kind": error.kind, "rhs": error.rhs.tag,
                "retry": error.reason == PBatchErrorReason::Resource}),
            );
            std::process::exit(3);
        }
        Some(true) => {}
    }
    let (result, result_digest) = library
        .batch_read_result(&highest.join(RESULT_FILE))
        .unwrap_or_else(|error| fault(package, format!("result: {error}")));
    if result.contribution != digest {
        fault(
            package,
            format!("result.rpb names contribution {}", result.contribution),
        );
    }
    if result.rhs.len() != contribution.rhs.len() {
        fault(
            package,
            "result.rpb has another number of right-hand sides".to_owned(),
        );
    }
    // stats.json beside the result: one entry per RHS, in contribution order, with the result's tag and rhs_digest.
    let stats = batch_read_stats(&highest.join(STATS_FILE))
        .unwrap_or_else(|error| fault(package, format!("stats.json: {error}")));
    if stats.rhs.len() != result.rhs.len()
        || stats.rhs.iter().zip(&result.rhs).any(|(entry, reduced)| {
            entry.tag != reduced.tag || entry.rhs_digest != reduced.rhs_digest
        })
    {
        fault(
            package,
            "stats.json does not list the result's right-hand sides in order".to_owned(),
        );
    }
    for (rhs, reduced) in contribution.rhs.iter().zip(&result.rhs) {
        let expected = library
            .batch_rhs_digest(&contribution.options, &rhs.inputs)
            .unwrap_or_else(|error| fault(package, format!("rhs digest: {error}")));
        if reduced.tag != rhs.tag || reduced.rhs_digest != expected {
            fault(
                package,
                format!("the echo of right-hand side '{}' does not match", rhs.tag),
            );
        }
    }
    pretty(
        &serde_json::json!({"contribution": digest, "outcome": "result", "result": result_digest,
        "rhs": result.rhs.len(), "runner": result.runner, "runner_sha256": result.runner_sha256}),
    );
    Ok(())
}
