//! RustRed saved applications (mode `saved-application`).
//!
//! A saved application directory (RustRed `saved_application/package.rs`,
//! `transport.rs`, `route_addon.rs`; schema `rustred.saved-application.v1`)
//! holds `application.json`, two text descriptors (`selection`, `queries`)
//! and native payloads: owner programs (`payloads[]`, `RRPBIN` binary
//! programs) and terminal maps (`terminal_maps`, optional `terminal_layer`,
//! `RR-APPLY-MAPS-01`, see [`crate::maps`]). A descriptor records the native
//! `path`, `bytes` and `blake3`; a payload is a plain file or, with encoding
//! `gzip-chunks-v1`, one gzip stream (flate2 fast) cut into parts of at most
//! 32 MiB named `objects/<native blake3>.<NNNNN>.rrbin.gz.part`, each with its
//! `path`, `bytes` and `blake3`. `selection.json` lists the owner programs
//! again with `path`, `bytes` (checked by the loader against the payloads)
//! and `sha256`, and `total_bundle_bytes` (the owners' sum). The optional
//! route-preparation add-on (`RR-SAVED-ROUTES1`) names the selection by its
//! blake3 in a bincode header and ends with a blake3 of the file.
//!
//! The converter:
//! - checks the input against its descriptors (part sizes and blake3, one
//!   gzip member, decoded size and blake3, the selection entries), and
//!   refuses files `application.json` does not reference;
//! - converts every distinct payload once and packs it as RustRed's writer
//!   does (flate2 fast, 32 MiB parts named by the new native blake3); the
//!   part count must stay the same (else refused: the descriptors are edited
//!   in place);
//! - converts the domain-rule overlays (`selection.json`
//!   `domain_rule_overlays`, binary program kind 6) after all other payloads
//!   and rebinds the base-owner blake3 inside each overlay's program record
//!   to the converted owner (RustRed checks it against the owner's bytes when
//!   it loads the overlay); an overlay whose base owner is no converted
//!   payload, or a kind-6 payload not listed as an overlay, is refused;
//! - rewrites `selection.json` and `application.json` in place: every old
//!   digest of a converted object (native blake3 and sha256, part blake3 and
//!   sha256, the selection's blake3) is replaced by the new one wherever it
//!   is a 64-digit hexadecimal run in the text (values, paths, keys), and the
//!   byte counts of descriptors, parts, selection entries and
//!   `total_bundle_bytes` are set; every other byte is kept, and both edits
//!   are checked on the parsed documents;
//! - rewrites the route add-on header (same length) and its checksum.
//!
//! Statistics recorded when the application was composed (for example the
//! size gate's byte counts in `metadata`) are kept as recorded. The report
//! lists every old -> new digest, for the manifests of packages that ship
//! the application.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use serde_json::{Value, json};

use crate::atom::Stats;
use crate::cursor::Cursor;
use crate::error::{Error, Result};
use crate::json_edit::{self, Seg};
use crate::library::{self, Budget};
use crate::maps;
use crate::rustred::{self, FileKind};
use crate::sha256::sha256_hex;

pub const APPLICATION_FILE: &str = "application.json";
pub const SCHEMA: &str = "rustred.saved-application.v1";
pub const ENCODING: &str = "gzip-chunks-v1";
pub const CHUNK_BYTES: usize = 32 << 20;
pub const REPORT_SCHEMA: &str = "rustred.symbolica-migrate.saved-application-report.v1";
const KNOWN_KEYS: [&str; 8] = [
    "schema",
    "metadata",
    "selection",
    "queries",
    "terminal_maps",
    "terminal_layer",
    "payloads",
    "load_boundary",
];
const DESCRIPTOR_KEYS: [&str; 5] = ["path", "bytes", "blake3", "encoding", "chunks"];
const SELECTION_GROUPS: [&str; 3] = ["owners", "domain_rule_overlays", "preferred_owner_programs"];
pub const ROUTES_MAGIC: &[u8; 16] = b"RR-SAVED-ROUTES1";
pub const ROUTES_SCHEMA: &str = "rustred.saved-application.route-preparation.v1";

fn bad(what: impl Into<String>) -> Error {
    Error::Application { what: what.into() }
}

fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn is_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn safe_relative(path: &str) -> bool {
    !path.is_empty() && Path::new(path).components().all(|c| matches!(c, Component::Normal(_)))
}

/// Options of [`convert_application`].
#[derive(Clone, Debug)]
pub struct Options {
    pub workers: usize,
    pub memory_budget: u64,
    /// Route-preparation add-on to rewrite: (input, output).
    pub route_addon: Option<(std::path::PathBuf, std::path::PathBuf)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Part {
    path: String,
    bytes: u64,
    blake3: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Descriptor {
    path: String,
    bytes: u64,
    blake3: String,
    chunks: Option<Vec<Part>>,
}

fn descriptor(v: &Value, at: &str) -> Result<Descriptor> {
    let o = v.as_object().ok_or_else(|| bad(format!("{at}: not an object")))?;
    if let Some(k) = o.keys().find(|k| !DESCRIPTOR_KEYS.contains(&k.as_str())) {
        return Err(bad(format!("{at}: unknown descriptor key {k:?}")));
    }
    let path = o.get("path").and_then(Value::as_str).filter(|p| safe_relative(p));
    let bytes = o.get("bytes").and_then(Value::as_u64);
    let digest = o.get("blake3").and_then(Value::as_str).filter(|d| is_digest(d));
    let (Some(path), Some(bytes), Some(digest)) = (path, bytes, digest) else {
        return Err(bad(format!("{at}: needs a relative path, bytes and a lowercase blake3")));
    };
    let chunks = match (o.get("encoding"), o.get("chunks")) {
        (None, None) => None,
        (None, Some(Value::Array(a))) if a.is_empty() => None,
        (Some(Value::String(e)), Some(Value::Array(a))) if e == ENCODING && !a.is_empty() => {
            let mut parts = Vec::with_capacity(a.len());
            let mut seen = BTreeSet::new();
            for (j, c) in a.iter().enumerate() {
                let c = c.as_object().ok_or_else(|| bad(format!("{at}.chunks[{j}]: not an object")))?;
                if let Some(k) = c.keys().find(|k| !matches!(k.as_str(), "path" | "bytes" | "blake3")) {
                    return Err(bad(format!("{at}.chunks[{j}]: unknown key {k:?}")));
                }
                let p = c.get("path").and_then(Value::as_str).filter(|p| safe_relative(p));
                let n = c.get("bytes").and_then(Value::as_u64).filter(|n| (1..=CHUNK_BYTES as u64).contains(n));
                let d = c.get("blake3").and_then(Value::as_str).filter(|d| is_digest(d));
                let (Some(p), Some(n), Some(d)) = (p, n, d) else {
                    return Err(bad(format!("{at}.chunks[{j}]: invalid part")));
                };
                if p != format!("objects/{digest}.{j:05}.rrbin.gz.part") {
                    return Err(bad(format!(
                        "{at}.chunks[{j}]: part path {p:?} is not named after the native blake3 as RustRed names parts"
                    )));
                }
                if !seen.insert(p.to_owned()) {
                    return Err(bad(format!("{at}: part {p} listed twice")));
                }
                parts.push(Part {
                    path: p.to_owned(),
                    bytes: n,
                    blake3: d.to_owned(),
                });
            }
            Some(parts)
        }
        _ => return Err(bad(format!("{at}: unsupported payload transport"))),
    };
    Ok(Descriptor {
        path: path.to_owned(),
        bytes,
        blake3: digest.to_owned(),
        chunks,
    })
}

/// Replace every maximal run of exactly 64 lowercase hexadecimal digits that
/// is a key of `map`. Returns the text and the number of replacements.
pub fn substitute_digests(text: &[u8], map: &BTreeMap<String, String>) -> (Vec<u8>, usize) {
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let mut out = Vec::with_capacity(text.len());
    let mut n = 0;
    let mut i = 0;
    while i < text.len() {
        if !hex(text[i]) {
            out.push(text[i]);
            i += 1;
            continue;
        }
        let start = i;
        while i < text.len() && hex(text[i]) {
            i += 1;
        }
        let run = &text[start..i];
        match (run.len() == 64).then(|| map.get(std::str::from_utf8(run).unwrap())).flatten() {
            Some(new) => {
                out.extend_from_slice(new.as_bytes());
                n += 1;
            }
            None => out.extend_from_slice(run),
        }
    }
    (out, n)
}

fn substitute_value(v: &Value, map: &BTreeMap<String, String>) -> Value {
    let s = |t: &str| String::from_utf8(substitute_digests(t.as_bytes(), map).0).unwrap();
    match v {
        Value::String(t) => Value::String(s(t)),
        Value::Array(a) => Value::Array(a.iter().map(|x| substitute_value(x, map)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (s(k), substitute_value(x, map))).collect()),
        other => other.clone(),
    }
}

/// Substitute digests in a JSON text and set the numbers at `numbers` (paths
/// in the substituted document); check the result on the parsed documents.
fn rewrite_json(
    text: &[u8],
    map: &BTreeMap<String, String>,
    numbers: &dyn Fn(&[Seg]) -> Option<u64>,
    what: &str,
) -> Result<(Vec<u8>, usize, usize)> {
    let (subst, replaced) = substitute_digests(text, map);
    let mut edits = Vec::new();
    let mut changes = Vec::new();
    json_edit::scan(&subst, &mut |p, raw, span| {
        if let Some(n) = numbers(p) {
            let new = n.to_string();
            if raw != new.as_bytes() {
                edits.push((span, new));
                changes.push((p.to_vec(), json!(n)));
            }
        }
    })?;
    let edited = json_edit::apply(&subst, edits)?;
    // The edited text must parse to the original with every string
    // substituted and exactly the chosen numbers set.
    let original: Value = serde_json::from_slice(text).map_err(|e| bad(format!("{what}: {e}")))?;
    let expected = serde_json::to_vec(&substitute_value(&original, map)).expect("serialize");
    json_edit::verify(&expected, &edited, &changes).map_err(|e| bad(format!("{what}: {e}")))?;
    Ok((edited, replaced, changes.len()))
}

#[derive(Clone, Debug, Default)]
struct PartInfo {
    path: String,
    bytes: u64,
    blake3: String,
    sha256: String,
}

#[derive(Clone, Debug, Default)]
struct Side {
    path: String,
    bytes: u64,
    blake3: String,
    sha256: String,
    parts: Vec<PartInfo>,
}

fn side_json(s: &Side) -> Value {
    json!({"path": s.path, "bytes": s.bytes, "blake3": s.blake3, "sha256": s.sha256,
        "parts": s.parts.iter().map(|p| json!({"path": p.path, "bytes": p.bytes, "blake3": p.blake3, "sha256": p.sha256})).collect::<Vec<_>>()})
}

/// Bytes on disk: the parts, or the plain file.
fn stored_bytes(s: &Side) -> u64 {
    if s.parts.is_empty() { s.bytes } else { s.parts.iter().map(|p| p.bytes).sum() }
}

struct Converted {
    kind: String,
    old: Side,
    new: Side,
    stats: Stats,
    seconds: f64,
    /// Domain-rule overlays: the base owner's native blake3, old and new.
    overlay_base: Option<(String, String)>,
}

fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|e| Error::io(path.display().to_string(), e))
}

/// Decode, convert and pack one payload; parts are written below `tmp`.
/// `bases` is given exactly for the payloads `selection.json` lists as
/// domain-rule overlays: the old -> new native blake3 of every converted
/// owner, to rebind the overlay's base owner digest.
fn convert_payload(
    input: &Path,
    tmp: &Path,
    d: &Descriptor,
    maps_role: bool,
    bases: Option<&BTreeMap<String, String>>,
) -> Result<Converted> {
    let started = Instant::now();
    let mut old = Side {
        path: d.path.clone(),
        bytes: d.bytes,
        blake3: d.blake3.clone(),
        ..Side::default()
    };
    let native = match &d.chunks {
        None => read(&input.join(&d.path))?,
        Some(parts) => {
            let mut z = Vec::new();
            for p in parts {
                let b = read(&input.join(&p.path))?;
                if b.len() as u64 != p.bytes || blake3_hex(&b) != p.blake3 {
                    return Err(bad(format!("{}: size or blake3 differs from application.json", p.path)));
                }
                old.parts.push(PartInfo {
                    path: p.path.clone(),
                    bytes: p.bytes,
                    blake3: p.blake3.clone(),
                    sha256: sha256_hex(&b),
                });
                z.extend_from_slice(&b);
            }
            rustred::gunzip(&z, d.bytes as usize).map_err(|e| e.in_file(d.path.clone()))?
        }
    };
    if native.len() as u64 != d.bytes || blake3_hex(&native) != d.blake3 {
        return Err(bad(format!("{}: decoded size or blake3 differs from application.json", d.path)));
    }
    old.sha256 = sha256_hex(&native);
    if rustred::is_gzip(&native) {
        return Err(bad(format!("{}: a native payload is gzip data", d.path)));
    }
    let mut stats = Stats::default();
    let (mut out, kind, _) = rustred::convert_file(&native, &mut stats).map_err(|e| e.in_file(d.path.clone()))?;
    drop(native);
    let mut overlay_base = None;
    match (maps_role, kind, bases) {
        (true, FileKind::Maps, None) => {}
        (false, FileKind::Program(k), None) if k != rustred::DOMAIN_RULES_KIND => {}
        (false, FileKind::Program(rustred::DOMAIN_RULES_KIND), Some(bases)) => {
            let at = rustred::overlay_base_digest_at(&out).map_err(|e| e.in_file(d.path.clone()))?;
            let mut old = [0u8; 32];
            old.copy_from_slice(&out[at..at + 32]);
            let old = blake3::Hash::from_bytes(old).to_hex().to_string();
            let new = bases.get(&old).ok_or_else(|| {
                bad(format!("{}: the overlay's base owner {old} is no converted owner of this application", d.path))
            })?;
            let new_bytes = blake3::Hash::from_hex(new.as_str()).map_err(|e| Error::SelfCheck { what: e.to_string() })?;
            out[at..at + 32].copy_from_slice(new_bytes.as_bytes());
            overlay_base = Some((old, new.clone()));
        }
        _ => {
            return Err(bad(format!(
                "{}: unexpected content {} for its descriptor{}",
                d.path,
                kind.name(),
                if bases.is_some() { " (listed as a domain-rule overlay)" } else { "" }
            )));
        }
    }
    let digest = blake3_hex(&out);
    let mut new = Side {
        path: d.path.replace(&d.blake3, &digest),
        bytes: out.len() as u64,
        blake3: digest.clone(),
        sha256: sha256_hex(&out),
        parts: Vec::new(),
    };
    match &d.chunks {
        None => library::write_file(&tmp.join(&new.path), &out)?,
        Some(parts) => {
            let mut e = flate2::write::GzEncoder::new(Vec::with_capacity(out.len() / 4), flate2::Compression::fast());
            e.write_all(&out).map_err(|e| Error::io(d.path.clone(), e))?;
            let z = e.finish().map_err(|e| Error::io(d.path.clone(), e))?;
            let pieces: Vec<&[u8]> = z.chunks(CHUNK_BYTES).collect();
            if pieces.len() != parts.len() {
                return Err(bad(format!(
                    "{}: {} gzip parts before and {} after conversion; the descriptors cannot be edited in place",
                    d.path,
                    parts.len(),
                    pieces.len()
                )));
            }
            for (j, piece) in pieces.iter().enumerate() {
                let path = format!("objects/{digest}.{j:05}.rrbin.gz.part");
                library::write_file(&tmp.join(&path), piece)?;
                new.parts.push(PartInfo {
                    path,
                    bytes: piece.len() as u64,
                    blake3: blake3_hex(piece),
                    sha256: sha256_hex(piece),
                });
            }
        }
    }
    Ok(Converted {
        kind: kind.name(),
        old,
        new,
        stats,
        seconds: started.elapsed().as_secs_f64(),
        overlay_base,
    })
}

/// Convert `jobs` (native blake3, maps role, descriptor) with `workers`
/// threads under the memory budget; the first error aborts.
fn convert_jobs(
    input: &Path,
    tmp: &Path,
    jobs: &[(String, bool, Descriptor)],
    opts: &Options,
    bases: Option<&BTreeMap<String, String>>,
) -> Result<BTreeMap<String, Converted>> {
    let budget = Budget {
        used: Mutex::new(0),
        cv: Condvar::new(),
        limit: opts.memory_budget.max(64 << 20),
    };
    let next = AtomicUsize::new(0);
    let abort = AtomicBool::new(false);
    let done: Mutex<BTreeMap<String, Converted>> = Mutex::new(BTreeMap::new());
    let first_error: Mutex<Option<Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..opts.workers.max(1) {
            std::thread::Builder::new()
                .stack_size(32 << 20)
                .spawn_scoped(s, || {
                    loop {
                        if abort.load(Ordering::Relaxed) {
                            break;
                        }
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some((digest, m, d)) = jobs.get(i) else { break };
                        let held = budget.acquire(3 * d.bytes + (64 << 20));
                        let r = convert_payload(input, tmp, d, *m, bases);
                        budget.release(held);
                        match r {
                            Ok(c) => {
                                done.lock().unwrap().insert(digest.clone(), c);
                            }
                            Err(e) => {
                                abort.store(true, Ordering::Relaxed);
                                first_error.lock().unwrap().get_or_insert(e);
                                break;
                            }
                        }
                    }
                })
                .expect("spawn worker");
        }
    });
    if let Some(e) = first_error.into_inner().unwrap() {
        return Err(e);
    }
    Ok(done.into_inner().unwrap())
}

/// Rewrite a route-preparation add-on for a new selection blake3.
pub fn rewrite_route_addon(bytes: &[u8], family_fingerprint: &str, old_selection: &str, new_selection: &str) -> Result<Vec<u8>> {
    if bytes.len() < ROUTES_MAGIC.len() + 32 || !bytes.starts_with(ROUTES_MAGIC) {
        return Err(Error::BadMagic {
            what: "RustRed route preparation add-on",
        });
    }
    let (content, checksum) = bytes.split_at(bytes.len() - 32);
    if blake3::hash(content).as_bytes() != checksum {
        return Err(bad("route add-on checksum mismatch"));
    }
    let mut c = Cursor::new(&content[ROUTES_MAGIC.len()..], "route add-on");
    let header_at = ROUTES_MAGIC.len() + 8;
    let header = c.take_u64_len()?;
    let _body = c.take_u64_len()?;
    if c.remaining() != 0 {
        return Err(Error::TrailingBytes {
            what: "route add-on",
            count: c.remaining(),
        });
    }
    let mut h = Cursor::new(header, "route add-on header");
    let string = |h: &mut Cursor| -> Result<(usize, String)> {
        let n = maps::len(h, 1)?;
        let at = h.pos();
        let s = std::str::from_utf8(h.take(n)?).map_err(|_| bad("route add-on header string is not UTF-8"))?;
        Ok((at, s.to_owned()))
    };
    let (_, schema) = string(&mut h)?;
    if schema != ROUTES_SCHEMA {
        return Err(bad(format!("route add-on schema {schema:?}")));
    }
    string(&mut h)?; // verified-map semantics (copied)
    let (_, fingerprint) = string(&mut h)?;
    if fingerprint != family_fingerprint {
        return Err(bad("route add-on written for another integral family"));
    }
    let (at, selection) = string(&mut h)?;
    if selection != old_selection {
        return Err(bad(format!("route add-on written for selection {selection}, not {old_selection}")));
    }
    maps::uvar(&mut h, u64::MAX)?;
    maps::uvar(&mut h, u64::MAX)?;
    if h.remaining() != 0 {
        return Err(Error::TrailingBytes {
            what: "route add-on header",
            count: h.remaining(),
        });
    }
    if new_selection.len() != selection.len() {
        return Err(bad("selection digests differ in length"));
    }
    let mut out = content.to_vec();
    let start = header_at + at;
    out[start..start + selection.len()].copy_from_slice(new_selection.as_bytes());
    let sum = blake3::hash(&out);
    out.extend_from_slice(sum.as_bytes());
    Ok(out)
}

/// The conversion summary written as the report.
pub struct Report {
    pub json: Value,
}

/// Convert the saved application in `input` into `output` (must not exist).
pub fn convert_application(input: &Path, output: &Path, opts: &Options) -> Result<Report> {
    let started = Instant::now();
    if output.exists() {
        return Err(bad(format!("{} exists; refusing to overwrite", output.display())));
    }
    if let Some((_, out)) = &opts.route_addon
        && out.exists()
    {
        return Err(bad(format!("{} exists; refusing to overwrite", out.display())));
    }
    let app_text = read(&input.join(APPLICATION_FILE))?;
    let app: Value = serde_json::from_slice(&app_text).map_err(|e| bad(format!("{APPLICATION_FILE}: {e}")))?;
    if app["schema"] != SCHEMA {
        return Err(bad(format!("{APPLICATION_FILE}: schema is not {SCHEMA}")));
    }
    if let Some(k) = app.as_object().and_then(|o| o.keys().find(|k| !KNOWN_KEYS.contains(&k.as_str()))) {
        return Err(bad(format!("{APPLICATION_FILE}: unknown key {k:?}")));
    }
    // Descriptors: (role, json path prefix, descriptor).
    let mut descs: Vec<(bool, Vec<Seg>, Descriptor)> = Vec::new();
    for (i, p) in app["payloads"].as_array().ok_or_else(|| bad("payloads is not a list"))?.iter().enumerate() {
        descs.push((false, vec![Seg::Key("payloads".into()), Seg::Index(i)], descriptor(p, &format!("payloads[{i}]"))?));
    }
    for k in ["terminal_maps", "terminal_layer"] {
        if let Some(v) = app.get(k) {
            descs.push((true, vec![Seg::Key(k.into())], descriptor(v, k)?));
        }
    }
    if !descs.iter().any(|(m, _, _)| *m) {
        return Err(bad("no terminal_maps descriptor"));
    }
    let selection = descriptor(&app["selection"], "selection")?;
    let queries = descriptor(&app["queries"], "queries")?;
    if selection.chunks.is_some() || queries.chunks.is_some() {
        return Err(bad("compressed selection or queries descriptors are not handled"));
    }
    // Distinct payloads by native blake3 (RustRed exports a shared payload once).
    let mut unique: BTreeMap<String, (bool, Descriptor)> = BTreeMap::new();
    for (m, _, d) in &descs {
        match unique.get(&d.blake3) {
            Some((m0, d0)) if m0 != m || d0 != d => {
                return Err(bad(format!("payload {} listed twice with different descriptors", d.blake3)));
            }
            _ => {
                unique.insert(d.blake3.clone(), (*m, d.clone()));
            }
        }
    }
    // Every input file must be referenced.
    let mut referenced: BTreeSet<String> = [APPLICATION_FILE.to_owned(), selection.path.clone(), queries.path.clone()].into();
    for (_, d) in unique.values() {
        match &d.chunks {
            None => {
                referenced.insert(d.path.clone());
            }
            Some(parts) => referenced.extend(parts.iter().map(|p| p.path.clone())),
        }
    }
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    library::walk(input, "", &mut files, &mut dirs)?;
    let present: BTreeSet<String> = files.iter().cloned().collect();
    if let Some(f) = present.difference(&referenced).next() {
        return Err(bad(format!("{f} is not referenced by {APPLICATION_FILE}")));
    }
    if let Some(f) = referenced.difference(&present).next() {
        return Err(bad(format!("{f} is referenced by {APPLICATION_FILE} but missing")));
    }
    let family_fingerprint = app["metadata"]["family_fingerprint"].as_str().map(str::to_owned);

    let name = output.file_name().and_then(|n| n.to_str()).ok_or_else(|| bad("output has no file name"))?;
    let parent = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let tmp = parent.join(format!(".{name}.partial-{}", std::process::id()));
    if tmp.exists() {
        return Err(bad(format!("{} exists", tmp.display())));
    }
    fs::create_dir(&tmp).map_err(|e| Error::io(tmp.display().to_string(), e))?;
    let result = (|| -> Result<(Report, Option<Vec<u8>>)> {
        library::set_mode(&tmp, 0o755)?;
        for d in &dirs {
            let p = tmp.join(d);
            fs::create_dir(&p).map_err(|e| Error::io(p.display().to_string(), e))?;
            library::set_mode(&p, 0o755)?;
        }
        // selection.json names the domain-rule overlays; an overlay names its
        // base owner by the owner's native blake3. Convert every other payload
        // first, then the overlays with the old -> new owner digests.
        let sel_text = read(&input.join(&selection.path))?;
        if sel_text.len() as u64 != selection.bytes || blake3_hex(&sel_text) != selection.blake3 {
            return Err(bad(format!("{}: size or blake3 differs from application.json", selection.path)));
        }
        let sel: Value = serde_json::from_slice(&sel_text).map_err(|e| bad(format!("{}: {e}", selection.path)))?;
        let overlay_paths: BTreeSet<&str> = sel
            .get("domain_rule_overlays")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|e| e["path"].as_str().ok_or_else(|| bad("selection domain_rule_overlays entry without a path")))
            .collect::<Result<_>>()?;
        let mut first: Vec<(String, bool, Descriptor)> = Vec::new();
        let mut second: Vec<(String, bool, Descriptor)> = Vec::new();
        for (digest, (m, d)) in &unique {
            let job = (digest.clone(), *m, d.clone());
            if overlay_paths.contains(d.path.as_str()) {
                if *m {
                    return Err(bad(format!("{}: terminal maps listed as a domain-rule overlay", d.path)));
                }
                second.push(job);
            } else {
                first.push(job);
            }
        }
        if second.len() != overlay_paths.len() {
            return Err(bad("a selection domain_rule_overlays path names no payload"));
        }
        // Largest first.
        for jobs in [&mut first, &mut second] {
            jobs.sort_by(|a, b| b.2.bytes.cmp(&a.2.bytes).then(a.0.cmp(&b.0)));
        }
        let mut done = convert_jobs(input, &tmp, &first, opts, None)?;
        let bases: BTreeMap<String, String> = done
            .values()
            .filter(|c| c.kind.starts_with("program-kind-"))
            .map(|c| (c.old.blake3.clone(), c.new.blake3.clone()))
            .collect();
        done.extend(convert_jobs(input, &tmp, &second, opts, Some(&bases))?);

        // Old -> new digests (with their roles, for the report).
        let mut map: BTreeMap<String, String> = BTreeMap::new();
        let mut roles: Vec<Value> = Vec::new();
        let mut add = |old: &str, new: &str, role: String, map: &mut BTreeMap<String, String>| -> Result<()> {
            if old == new {
                return Ok(());
            }
            match map.insert(old.to_owned(), new.to_owned()) {
                Some(prev) if prev != new => Err(Error::SelfCheck {
                    what: format!("digest {old} maps to {prev} and {new}"),
                }),
                _ => {
                    roles.push(json!({"old": old, "new": new, "role": role}));
                    Ok(())
                }
            }
        };
        for c in done.values() {
            add(&c.old.blake3, &c.new.blake3, format!("native blake3 of {}", c.old.path), &mut map)?;
            add(&c.old.sha256, &c.new.sha256, format!("native sha256 of {}", c.old.path), &mut map)?;
            for (o, n) in c.old.parts.iter().zip(&c.new.parts) {
                add(&o.blake3, &n.blake3, format!("blake3 of part {}", o.path), &mut map)?;
                add(&o.sha256, &n.sha256, format!("sha256 of part {}", o.path), &mut map)?;
            }
        }
        let by_new_path: BTreeMap<String, &Converted> = done.values().map(|c| (c.new.path.clone(), c)).collect();
        let by_old_path: BTreeMap<&str, &Converted> = done.values().map(|c| (c.old.path.as_str(), c)).collect();

        // selection.json (read and checked above).
        let mut entries = 0usize;
        for g in SELECTION_GROUPS {
            for (i, e) in sel.get(g).and_then(Value::as_array).into_iter().flatten().enumerate() {
                let p = e["path"].as_str().unwrap_or_default();
                let c = by_old_path
                    .get(p)
                    .ok_or_else(|| bad(format!("selection {g}[{i}]: path {p:?} is no payload")))?;
                if e["bytes"].as_u64() != Some(c.old.bytes) {
                    return Err(bad(format!("selection {g}[{i}]: bytes differ from the payload")));
                }
                if let Some(s) = e.get("sha256")
                    && s.as_str() != Some(c.old.sha256.as_str())
                {
                    return Err(bad(format!("selection {g}[{i}]: sha256 differs from the payload")));
                }
                entries += 1;
            }
        }
        if entries != app["payloads"].as_array().map_or(0, Vec::len) {
            return Err(bad("selection entries and payloads differ in number"));
        }
        let owners_old: u64 = sel["owners"].as_array().into_iter().flatten().filter_map(|e| e["bytes"].as_u64()).sum();
        let owners_new: u64 = sel["owners"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| by_old_path[e["path"].as_str().unwrap()].new.bytes)
            .sum();
        if let Some(t) = sel.get("total_bundle_bytes")
            && t.as_u64() != Some(owners_old)
        {
            return Err(bad("selection total_bundle_bytes is not the owners' byte sum; cannot be updated"));
        }
        let sel_numbers = |p: &[Seg]| -> Option<u64> {
            match p {
                [Seg::Key(k)] if k == "total_bundle_bytes" => Some(owners_new),
                [Seg::Key(g), Seg::Index(i), Seg::Key(f)] if f == "bytes" && SELECTION_GROUPS.contains(&g.as_str()) => {
                    // The path was substituted already: find the entry's new path.
                    let old = sel[g.as_str()][*i]["path"].as_str()?;
                    Some(by_old_path.get(old)?.new.bytes)
                }
                _ => None,
            }
        };
        let (sel_new, sel_replaced, sel_numbers_set) = rewrite_json(&sel_text, &map, &sel_numbers, &selection.path)?;
        let sel_new_blake3 = blake3_hex(&sel_new);
        add(&selection.blake3, &sel_new_blake3, format!("blake3 of {}", selection.path), &mut map)?;
        add(&sha256_hex(&sel_text), &sha256_hex(&sel_new), format!("sha256 of {}", selection.path), &mut map)?;
        library::write_file(&tmp.join(&selection.path), &sel_new)?;

        // queries.json: unchanged.
        let q = read(&input.join(&queries.path))?;
        if q.len() as u64 != queries.bytes || blake3_hex(&q) != queries.blake3 {
            return Err(bad(format!("{}: size or blake3 differs from application.json", queries.path)));
        }
        library::write_file(&tmp.join(&queries.path), &q)?;

        // application.json.
        let app_numbers = |p: &[Seg]| -> Option<u64> {
            let (head, rest): (&[Seg], &[Seg]) = match p {
                [Seg::Key(k), Seg::Index(_), ..] if k == "payloads" => p.split_at(2),
                [Seg::Key(k), ..] if k == "terminal_maps" || k == "terminal_layer" => p.split_at(1),
                [Seg::Key(k), Seg::Key(f)] if k == "selection" && f == "bytes" => return Some(sel_new.len() as u64),
                _ => return None,
            };
            let mut v = &app;
            for s in head {
                v = match s {
                    Seg::Key(k) => &v[k.as_str()],
                    Seg::Index(i) => &v[*i],
                };
            }
            let c = by_old_path.get(v["path"].as_str()?)?;
            match rest {
                [Seg::Key(f)] if f == "bytes" => Some(c.new.bytes),
                [Seg::Key(f), Seg::Index(j), Seg::Key(g)] if f == "chunks" && g == "bytes" => Some(c.new.parts.get(*j)?.bytes),
                _ => None,
            }
        };
        let (app_new, app_replaced, app_numbers_set) = rewrite_json(&app_text, &map, &app_numbers, APPLICATION_FILE)?;
        // Every descriptor must now describe its converted payload.
        let check: Value = serde_json::from_slice(&app_new).map_err(|e| bad(e.to_string()))?;
        for (_, at, _) in &descs {
            let mut v = &check;
            for s in at {
                v = match s {
                    Seg::Key(k) => &v[k.as_str()],
                    Seg::Index(i) => &v[*i],
                };
            }
            let d = descriptor(v, "converted descriptor")?;
            let c = by_new_path.get(&d.path).ok_or_else(|| Error::SelfCheck {
                what: format!("descriptor {} names no converted payload", d.path),
            })?;
            let parts: Option<Vec<Part>> = d.chunks.clone();
            let want: Option<Vec<Part>> = (!c.new.parts.is_empty()).then(|| {
                c.new.parts.iter().map(|p| Part { path: p.path.clone(), bytes: p.bytes, blake3: p.blake3.clone() }).collect()
            });
            if d.bytes != c.new.bytes || d.blake3 != c.new.blake3 || parts != want {
                return Err(Error::SelfCheck {
                    what: format!("descriptor of {} does not describe its converted payload", d.path),
                });
            }
        }
        let s = descriptor(&check["selection"], "converted selection")?;
        if s.bytes != sel_new.len() as u64 || s.blake3 != sel_new_blake3 {
            return Err(Error::SelfCheck {
                what: "selection descriptor".into(),
            });
        }
        library::write_file(&tmp.join(APPLICATION_FILE), &app_new)?;
        add(&sha256_hex(&app_text), &sha256_hex(&app_new), format!("sha256 of {APPLICATION_FILE}"), &mut map)?;

        // Route add-on.
        let mut addon = None;
        let mut addon_report = Value::Null;
        if let Some((ain, aout)) = &opts.route_addon {
            let bytes = read(ain)?;
            let fp = family_fingerprint.as_deref().ok_or_else(|| bad("metadata.family_fingerprint missing"))?;
            let new = rewrite_route_addon(&bytes, fp, &selection.blake3, &sel_new_blake3)?;
            add(&sha256_hex(&bytes), &sha256_hex(&new), format!("sha256 of {}", ain.display()), &mut map)?;
            addon_report = json!({"input": ain.display().to_string(), "output": aout.display().to_string(),
                "bytes": new.len(), "in_sha256": sha256_hex(&bytes), "out_sha256": sha256_hex(&new)});
            addon = Some(new);
        }

        // The output tree holds exactly the planned files.
        let mut out_files = Vec::new();
        let mut out_dirs = Vec::new();
        library::walk(&tmp, "", &mut out_files, &mut out_dirs)?;
        let mut expect: BTreeSet<String> = [APPLICATION_FILE.to_owned(), selection.path.clone(), queries.path.clone()].into();
        for c in done.values() {
            if c.new.parts.is_empty() {
                expect.insert(c.new.path.clone());
            } else {
                expect.extend(c.new.parts.iter().map(|p| p.path.clone()));
            }
        }
        if out_files.iter().cloned().collect::<BTreeSet<_>>() != expect || out_files.len() != expect.len() {
            return Err(Error::SelfCheck {
                what: "output files differ from the plan".into(),
            });
        }

        let mut totals = Stats::default();
        let mut rows = Vec::new();
        let (mut in_total, mut out_total) = (0u64, 0u64);
        for c in done.values() {
            totals.add(&c.stats);
            in_total += stored_bytes(&c.old);
            out_total += stored_bytes(&c.new);
            rows.push(json!({"kind": c.kind, "old": side_json(&c.old), "new": side_json(&c.new),
                "seconds": (c.seconds * 1000.0).round() / 1000.0,
                "states": c.stats.states, "atoms": c.stats.atoms, "rat_polys": c.stats.rat_polys,
                "overlay_base_owner": c.overlay_base.as_ref().map(|(o, n)| json!({"old": o, "new": n}))}));
        }
        let json = json!({
            "schema": REPORT_SCHEMA,
            "tool": {"name": "symbolica-migrate", "version": env!("CARGO_PKG_VERSION")},
            "from": {"symbolica_save_format": 6, "atom_storage_format": 1},
            "to": {"symbolica_save_format": 11, "atom_storage_format": 6},
            "input": input.display().to_string(),
            "output": output.display().to_string(),
            "workers": opts.workers,
            "payloads": {"descriptors": descs.len(), "distinct": done.len(),
                         "stored_bytes_in": in_total, "stored_bytes_out": out_total},
            "files": {
                APPLICATION_FILE: {"in_sha256": sha256_hex(&app_text), "out_sha256": sha256_hex(&app_new),
                    "in_bytes": app_text.len(), "out_bytes": app_new.len(),
                    "digests_replaced": app_replaced, "numbers_set": app_numbers_set},
                selection.path.clone(): {"in_sha256": sha256_hex(&sel_text), "out_sha256": sha256_hex(&sel_new),
                    "in_blake3": selection.blake3, "out_blake3": sel_new_blake3,
                    "in_bytes": sel_text.len(), "out_bytes": sel_new.len(),
                    "digests_replaced": sel_replaced, "numbers_set": sel_numbers_set},
                queries.path.clone(): {"sha256": sha256_hex(&q), "bytes": q.len(), "action": "copied"},
            },
            "route_addon": addon_report,
            "symbolica": {"states": totals.states, "atoms": totals.atoms, "nodes": totals.nodes,
                          "inline_integers": totals.inline_integers, "pow_flags": totals.pow_flags,
                          "floats": totals.floats, "rat_polys": totals.rat_polys,
                          "atom_bytes_in": totals.atom_bytes_in, "atom_bytes_out": totals.atom_bytes_out},
            "digest_map": roles,
            "entries": rows,
            "wall_seconds": (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
            "peak_rss_kib": library::peak_rss_kib(),
        });
        Ok((Report { json }, addon))
    })();
    match result {
        Ok((report, addon)) => {
            let addon_tmp = match (&opts.route_addon, &addon) {
                (Some((_, out)), Some(bytes)) => {
                    let n = out.file_name().and_then(|n| n.to_str()).unwrap_or("route-preparation.rrbin");
                    let t = out.with_file_name(format!(".{n}.partial-{}", std::process::id()));
                    if let Err(e) = library::write_file(&t, bytes) {
                        let _ = fs::remove_dir_all(&tmp);
                        return Err(e);
                    }
                    Some((t, out.clone()))
                }
                _ => None,
            };
            fs::rename(&tmp, output).map_err(|e| Error::io(output.display().to_string(), e))?;
            if let Some((t, out)) = addon_tmp {
                fs::rename(&t, &out).map_err(|e| Error::io(out.display().to_string(), e))?;
            }
            Ok(report)
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_runs_are_replaced_only_whole() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let map: BTreeMap<String, String> = [(a.clone(), b.clone())].into();
        let text = format!("{{\"p\":\"objects/{a}.00000.rrbin.gz.part\",\"{a}\":\"{a}\",\"x\":\"{a}0\",\"y\":\"A{a}\"}}");
        let (out, n) = substitute_digests(text.as_bytes(), &map);
        assert_eq!(n, 4);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("{{\"p\":\"objects/{b}.00000.rrbin.gz.part\",\"{b}\":\"{b}\",\"x\":\"{a}0\",\"y\":\"A{b}\"}}")
        );
    }

    #[test]
    fn rewrite_json_checks_the_parsed_result() {
        let a = "c".repeat(64);
        let b = "d".repeat(64);
        let map: BTreeMap<String, String> = [(a.clone(), b.clone())].into();
        let text = format!("{{\n  \"bytes\": 10,\n  \"blake3\": \"{a}\",\n  \"other\": 10\n}}\n");
        let numbers = |p: &[Seg]| (p == [Seg::Key("bytes".into())]).then_some(12);
        let (out, replaced, set) = rewrite_json(text.as_bytes(), &map, &numbers, "t").unwrap();
        assert_eq!((replaced, set), (1, 1));
        assert_eq!(String::from_utf8(out).unwrap(), format!("{{\n  \"bytes\": 12,\n  \"blake3\": \"{b}\",\n  \"other\": 10\n}}\n"));
    }

    #[test]
    fn route_addon_header_and_checksum_are_rewritten() {
        let put = |out: &mut Vec<u8>, s: &str| {
            out.push(s.len() as u8);
            out.extend_from_slice(s.as_bytes());
        };
        let old = "1".repeat(64);
        let new = "2".repeat(64);
        let mut header = Vec::new();
        put(&mut header, ROUTES_SCHEMA);
        put(&mut header, "semantics");
        put(&mut header, "fp");
        put(&mut header, &old);
        header.extend_from_slice(&[3, 4]);
        let body = b"routes".to_vec();
        let mut file = ROUTES_MAGIC.to_vec();
        file.extend_from_slice(&(header.len() as u64).to_le_bytes());
        file.extend_from_slice(&header);
        file.extend_from_slice(&(body.len() as u64).to_le_bytes());
        file.extend_from_slice(&body);
        let sum = blake3::hash(&file);
        file.extend_from_slice(sum.as_bytes());
        let out = rewrite_route_addon(&file, "fp", &old, &new).unwrap();
        assert_eq!(out.len(), file.len());
        let (content, checksum) = out.split_at(out.len() - 32);
        assert_eq!(blake3::hash(content).as_bytes(), checksum);
        let expect = String::from_utf8_lossy(&file[..file.len() - 32]).replace(&old, &new);
        assert_eq!(String::from_utf8_lossy(content), expect);
        assert!(rewrite_route_addon(&file, "other", &old, &new).is_err());
        assert!(rewrite_route_addon(&file, "fp", &new, &old).is_err());
        let mut corrupt = file.clone();
        corrupt[20] ^= 1;
        assert!(rewrite_route_addon(&corrupt, "fp", &old, &new).is_err());
    }

    /// A kind-6 envelope with a family section (tag 3) and the program
    /// record (tag 4): schema, base owner digest, then the rest.
    fn overlay(kind: u8, schema: &str, digest: [u8; 32]) -> Vec<u8> {
        let mut record = vec![schema.len() as u8];
        record.extend_from_slice(schema.as_bytes());
        record.extend_from_slice(&digest);
        record.extend_from_slice(b"rest of the record");
        let mut out = rustred::PROGRAM_MAGIC.to_vec();
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&[kind, 8, 0, 0]);
        out.extend_from_slice(&2u32.to_le_bytes());
        for (tag, bytes) in [(3u16, &b"family"[..]), (4u16, &record[..])] {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            out.extend_from_slice(bytes);
        }
        out
    }

    #[test]
    fn overlay_base_owner_digest_is_located_exactly() {
        let digest = [7u8; 32];
        let bytes = overlay(rustred::DOMAIN_RULES_KIND, rustred::DOMAIN_RULES_SCHEMA, digest);
        let at = rustred::overlay_base_digest_at(&bytes).unwrap();
        assert_eq!(&bytes[at..at + 32], &digest);
        assert_eq!(at, 20 + (12 + 6) + 12 + 1 + rustred::DOMAIN_RULES_SCHEMA.len());
        assert!(rustred::overlay_base_digest_at(&overlay(1, rustred::DOMAIN_RULES_SCHEMA, digest)).is_err());
        assert!(rustred::overlay_base_digest_at(&overlay(6, "rustred.partial-domain-rules.binary.v2", digest)).is_err());
        let truncated = &bytes[..bytes.len() - 40];
        assert!(rustred::overlay_base_digest_at(truncated).is_err());
        assert!(rustred::check_standalone(FileKind::Program(rustred::DOMAIN_RULES_KIND)).is_err());
        assert!(rustred::check_standalone(FileKind::Program(1)).is_ok());
    }
}
