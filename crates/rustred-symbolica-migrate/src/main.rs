//! `symbolica-migrate`: convert Symbolica save-format-6 artifacts to format 11.
//!
//! ```text
//! symbolica-migrate blob    --input FILE --output FILE [--kind auto|state|export|state-records|records]
//! symbolica-migrate file    --input FILE --output FILE
//! symbolica-migrate library --input DIR --output DIR [--workers N] [--memory-gb G] [--report FILE]
//!                           [--manifest FILE --manifest-output FILE --manifest-directory NAME]
//! symbolica-migrate saved-application --input DIR --output DIR [--workers N] [--memory-gb G]
//!                           [--report FILE] [--route-addon FILE --route-addon-output FILE]
//! ```
//! `blob` converts a raw Symbolica stream (mode A), `file` one RustRed
//! container (family file or binary program, gzip handled), `library` a
//! p-library package or a release directory (mode B), `saved-application` a
//! RustRed saved application directory (`application.json`, chunked payloads)
//! and optionally its route-preparation add-on. Outputs are written to
//! a temporary sibling and renamed; an existing output is never overwritten.
//! Exit status 0 on success, 1 on a refusal, 2 on a usage error.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use symbolica_migrate::library::{self, Options};
use symbolica_migrate::saved_app;
use symbolica_migrate::{BlobKind, Error, Stats, rustred, stream};

fn usage() -> ExitCode {
    eprintln!(
        "usage:\n  symbolica-migrate blob --input FILE --output FILE [--kind auto|state|export|state-records|records]\n  \
         symbolica-migrate file --input FILE --output FILE\n  \
         symbolica-migrate library --input DIR --output DIR [--workers N] [--memory-gb G] [--report FILE]\n    \
         [--manifest FILE --manifest-output FILE --manifest-directory NAME]\n  \
         symbolica-migrate saved-application --input DIR --output DIR [--workers N] [--memory-gb G] [--report FILE]\n    \
         [--route-addon FILE --route-addon-output FILE]"
    );
    ExitCode::from(2)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    if path.exists() {
        return Err(Error::Library {
            what: format!("{} exists; refusing to overwrite", path.display()),
        });
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("output");
    let tmp = path.with_file_name(format!(".{name}.partial-{}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| Error::Io {
        path: tmp.display().to_string(),
        source: e,
    })?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        Error::Io {
            path: path.display().to_string(),
            source: e,
        }
    })
}

fn stats_line(s: &Stats) -> String {
    format!(
        "states {} atoms {} nodes {} inline_integers {} pow_flags {} floats {} rat_polys {} (unverified {}) atom_bytes {} -> {}",
        s.states,
        s.atoms,
        s.nodes,
        s.inline_integers,
        s.pow_flags,
        s.floats,
        s.rat_polys,
        s.rat_polys_unverified,
        s.atom_bytes_in,
        s.atom_bytes_out
    )
}

fn run(cmd: &str, args: &HashMap<String, String>) -> Result<(), Error> {
    let get = |k: &str| args.get(k).map(PathBuf::from);
    let input = get("input").ok_or_else(|| Error::Library { what: "--input missing".into() })?;
    let output = get("output").ok_or_else(|| Error::Library { what: "--output missing".into() })?;
    match cmd {
        "blob" => {
            let kind = match args.get("kind") {
                None => None,
                Some(k) => BlobKind::parse(k).ok_or_else(|| Error::Library {
                    what: format!("unknown --kind {k}"),
                })?,
            };
            let src = std::fs::read(&input).map_err(|e| Error::Io {
                path: input.display().to_string(),
                source: e,
            })?;
            let (out, kind, stats) = stream::convert_blob(&src, kind).map_err(|e| e.in_file(input.display().to_string()))?;
            write_atomic(&output, &out)?;
            println!(
                "converted {} ({}): {} -> {} bytes; {}",
                input.display(),
                kind.name(),
                src.len(),
                out.len(),
                stats_line(&stats)
            );
        }
        "file" => {
            let src = std::fs::read(&input).map_err(|e| Error::Io {
                path: input.display().to_string(),
                source: e,
            })?;
            let mut stats = Stats::default();
            let (out, kind, gzip) = rustred::convert_file(&src, &mut stats).map_err(|e| e.in_file(input.display().to_string()))?;
            rustred::check_standalone(kind).map_err(|e| e.in_file(input.display().to_string()))?;
            write_atomic(&output, &out)?;
            println!(
                "converted {} ({}{}): {} -> {} bytes; {}",
                input.display(),
                kind.name(),
                if gzip { ", gzip" } else { "" },
                src.len(),
                out.len(),
                stats_line(&stats)
            );
        }
        "saved-application" => {
            let workers = match args.get("workers") {
                Some(w) => w.parse().map_err(|_| Error::Library { what: "--workers".into() })?,
                None => 4,
            };
            let gb: f64 = match args.get("memory-gb") {
                Some(g) => g.parse().map_err(|_| Error::Library { what: "--memory-gb".into() })?,
                None => 8.0,
            };
            let route_addon = match (get("route-addon"), get("route-addon-output")) {
                (Some(i), Some(o)) => Some((i, o)),
                (None, None) => None,
                _ => {
                    return Err(Error::Library {
                        what: "--route-addon and --route-addon-output go together".into(),
                    });
                }
            };
            let report_path = get("report").unwrap_or_else(|| {
                let name = output.file_name().and_then(|n| n.to_str()).unwrap_or("output");
                output.with_file_name(format!("{name}.conversion-report.json"))
            });
            if report_path.exists() {
                return Err(Error::Library {
                    what: format!("{} exists; refusing to overwrite", report_path.display()),
                });
            }
            let opts = saved_app::Options {
                workers,
                memory_budget: (gb * (1u64 << 30) as f64) as u64,
                route_addon,
            };
            let report = saved_app::convert_application(&input, &output, &opts)?;
            let mut text = serde_json::to_vec_pretty(&report.json).expect("report");
            text.push(b'\n');
            write_atomic(&report_path, &text)?;
            let j = &report.json;
            println!(
                "converted {} -> {}: payloads {} (distinct {}), stored bytes {} -> {}, atoms {}, wall {} s, peak RSS {} KiB; report {}",
                input.display(),
                output.display(),
                j["payloads"]["descriptors"],
                j["payloads"]["distinct"],
                j["payloads"]["stored_bytes_in"],
                j["payloads"]["stored_bytes_out"],
                j["symbolica"]["atoms"],
                j["wall_seconds"],
                j["peak_rss_kib"],
                report_path.display()
            );
        }
        "library" => {
            let workers = match args.get("workers") {
                Some(w) => w.parse().map_err(|_| Error::Library { what: "--workers".into() })?,
                None => std::thread::available_parallelism().map_or(1, |n| n.get()),
            };
            let gb: f64 = match args.get("memory-gb") {
                Some(g) => g.parse().map_err(|_| Error::Library { what: "--memory-gb".into() })?,
                None => 16.0,
            };
            let manifest = match (get("manifest"), get("manifest-output"), args.get("manifest-directory")) {
                (Some(i), Some(o), Some(d)) => Some((i, o, d.clone())),
                (None, None, None) => None,
                _ => {
                    return Err(Error::Library {
                        what: "--manifest, --manifest-output and --manifest-directory go together".into(),
                    });
                }
            };
            let report_path = get("report").unwrap_or_else(|| {
                let name = output.file_name().and_then(|n| n.to_str()).unwrap_or("output");
                output.with_file_name(format!("{name}.conversion-report.json"))
            });
            if report_path.exists() {
                return Err(Error::Library {
                    what: format!("{} exists; refusing to overwrite", report_path.display()),
                });
            }
            let opts = Options {
                workers,
                memory_budget: (gb * (1u64 << 30) as f64) as u64,
                manifest,
            };
            let report = library::convert_tree(&input, &output, &opts)?;
            let mut text = serde_json::to_vec_pretty(&report.json).expect("report");
            text.push(b'\n');
            write_atomic(&report_path, &text)?;
            let j = &report.json;
            println!(
                "converted {} -> {}: files {} (converted {}, copied {}, rewritten {}), bytes {} -> {}, wall {} s, peak RSS {} KiB; report {}",
                input.display(),
                output.display(),
                j["files"]["total"],
                j["files"]["converted"],
                j["files"]["copied"],
                j["files"]["rewritten"],
                j["bytes"]["input"],
                j["bytes"]["output"],
                j["wall_seconds"],
                j["peak_rss_kib"],
                report_path.display()
            );
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = argv.first().cloned() else {
        return usage();
    };
    if !matches!(cmd.as_str(), "blob" | "file" | "library" | "saved-application") {
        return usage();
    }
    let known = [
        "input",
        "output",
        "kind",
        "workers",
        "memory-gb",
        "report",
        "manifest",
        "manifest-output",
        "manifest-directory",
        "route-addon",
        "route-addon-output",
    ];
    let mut args = HashMap::new();
    let mut it = argv[1..].iter();
    while let Some(a) = it.next() {
        let Some(key) = a.strip_prefix("--").filter(|k| known.contains(k)) else {
            return usage();
        };
        let Some(v) = it.next() else {
            return usage();
        };
        if args.insert(key.to_owned(), v.clone()).is_some() {
            return usage();
        }
    }
    match run(&cmd, &args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("symbolica-migrate: refused ({}): {e}", e.kind());
            ExitCode::from(1)
        }
    }
}
