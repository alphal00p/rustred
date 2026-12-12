//! Directory conversion (mode B): a RustRed p-library package (a directory
//! with `library.json`) or a release directory (a `manifest.json` listing
//! `libraries[].directory`), converted into a new directory.
//!
//! - The input is only read. The output is written to a hidden sibling
//!   `.<name>.partial-<pid>` and renamed into place after every file is
//!   written and the output tree is checked against the plan; the output must
//!   not exist beforehand.
//! - Family files (`files.family_files[].file`) and owner payloads
//!   (`owners[].payload.file`, gzip when `encoding` says so) are converted;
//!   every other file is copied byte for byte, except that a copied file
//!   whose first bytes announce Symbolica data is refused (nothing is copied
//!   unconverted by accident).
//! - `library.json`: `symbolica_save_format` 6 -> 11 and the `bytes` of every
//!   converted file, edited in place ([`crate::json_edit`]); a release
//!   `manifest.json` (or an external one given with `--manifest`): `bytes`
//!   and `sha256` of every changed file. Every digest the manifest records is
//!   first checked against the input. A `SHA256SUMS` listing (`sha256sum`
//!   format) is checked against the input the same way and gets the new
//!   digests.
//! - Files are processed by `workers` threads under a memory budget; the
//!   output bytes do not depend on either.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use serde_json::{Value, json};

use crate::atom::Stats;
use crate::error::{Error, Result};
use crate::json_edit::{self, Seg};
use crate::rustred::{self, FileKind};
use crate::sha256::{Sha256, sha256_hex};

pub const LIBRARY_FILE: &str = "library.json";
pub const MANIFEST_FILE: &str = "manifest.json";
/// `sha256sum` listings some packages carry (batch p-library-1-4 packages).
pub const SUMS_FILE: &str = "SHA256SUMS";
pub const REPORT_SCHEMA: &str = "rustred.symbolica-migrate.report.v1";

/// Options of [`convert_tree`].
#[derive(Clone, Debug)]
pub struct Options {
    pub workers: usize,
    /// Bytes of file data held at once (estimated per file).
    pub memory_budget: u64,
    /// An external release manifest to check and update: (input, output,
    /// the `libraries[].directory` naming the converted library).
    pub manifest: Option<(PathBuf, PathBuf, String)>,
}

#[derive(Clone, Debug)]
enum Job {
    Convert { lib: usize, owner: Option<usize>, family: Option<usize> },
    Copy,
}

#[derive(Clone, Debug)]
struct FileResult {
    action: &'static str,
    kind: String,
    in_bytes: u64,
    out_bytes: u64,
    in_sha256: String,
    out_sha256: String,
    gzip: bool,
    stats: Stats,
    seconds: f64,
}

#[derive(Clone, Debug)]
struct Entry {
    file: String,
    bytes: Option<(u64, std::ops::Range<usize>, Vec<Seg>)>,
    encoding: Option<String>,
}

struct LibraryPlan {
    /// Directory relative to the input root ("" for a package input).
    dir: String,
    text: Vec<u8>,
    formats: Vec<(Vec<Seg>, std::ops::Range<usize>, String)>,
    families: Vec<Entry>,
    owners: Vec<Entry>,
}

fn rel_join(dir: &str, file: &str) -> String {
    if dir.is_empty() { file.to_owned() } else { format!("{dir}/{file}") }
}

fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|e| Error::io(path.display().to_string(), e))
}

/// A `library.json` value of a family or owner entry: (owner?, index, field,
/// raw value, span, path).
type Cell = (bool, usize, String, Vec<u8>, std::ops::Range<usize>, Vec<Seg>);

/// A `manifest.json` file field: (library, file, field, span, path, raw value).
type ManifestField = (usize, String, String, std::ops::Range<usize>, Vec<Seg>, String);

fn plan_library(root: &Path, dir: &str) -> Result<LibraryPlan> {
    let path = root.join(rel_join(dir, LIBRARY_FILE));
    let text = read(&path)?;
    let mut formats = Vec::new();
    // (owner?, index, field, raw value, span, path)
    let mut cells: Vec<Cell> = Vec::new();
    json_edit::scan(&text, &mut |p, raw, span| {
        if p.last().and_then(Seg::key) == Some("symbolica_save_format") {
            formats.push((p.to_vec(), span.clone(), String::from_utf8_lossy(raw).into_owned()));
        }
        let key = |i: usize| p.get(i).and_then(Seg::key);
        let index = |i: usize| p.get(i).and_then(Seg::index);
        let cell = if p.len() == 4 && key(0) == Some("files") && key(1) == Some("family_files") {
            index(2).zip(key(3)).map(|(i, f)| (false, i, f))
        } else if p.len() == 4 && key(0) == Some("owners") && key(2) == Some("payload") {
            index(1).zip(key(3)).map(|(i, f)| (true, i, f))
        } else {
            None
        };
        if let Some((owner, i, field)) = cell
            && matches!(field, "file" | "bytes" | "encoding")
        {
            cells.push((owner, i, field.to_owned(), raw.to_vec(), span, p.to_vec()));
        }
    })?;
    let mut families: BTreeMap<usize, Entry> = BTreeMap::new();
    let mut owners: BTreeMap<usize, Entry> = BTreeMap::new();
    let mut bad = None;
    for (owner, i, field, raw, span, path) in cells {
        let e = if owner { &mut owners } else { &mut families }.entry(i).or_insert_with(|| Entry {
            file: String::new(),
            bytes: None,
            encoding: None,
        });
        match field.as_str() {
            "file" => match json_edit::decode_string(&raw) {
                Some(s) => e.file = s,
                None => bad = Some(format!("{}: invalid file name", rel_join(dir, LIBRARY_FILE))),
            },
            "bytes" => match std::str::from_utf8(&raw).ok().and_then(|s| s.parse::<u64>().ok()) {
                Some(n) => e.bytes = Some((n, span, path)),
                None => bad = Some(format!("{}: invalid bytes value", rel_join(dir, LIBRARY_FILE))),
            },
            _ => e.encoding = json_edit::decode_string(&raw),
        }
    }
    if let Some(what) = bad {
        return Err(Error::Library { what });
    }
    let top: Vec<&(Vec<Seg>, std::ops::Range<usize>, String)> = formats.iter().filter(|(p, _, _)| p.len() == 1).collect();
    match top.as_slice() {
        [(_, _, v)] if v == "6" => {}
        [(_, _, v)] => {
            return Err(Error::Library {
                what: format!("{}: symbolica_save_format is {v}, not 6", rel_join(dir, LIBRARY_FILE)),
            });
        }
        _ => {
            return Err(Error::Library {
                what: format!("{}: no top-level symbolica_save_format", rel_join(dir, LIBRARY_FILE)),
            });
        }
    }
    for (p, _, v) in &formats {
        if v != "6" && v != "null" {
            return Err(Error::Library {
                what: format!("{}: symbolica_save_format {v} at {p:?}", rel_join(dir, LIBRARY_FILE)),
            });
        }
    }
    let families: Vec<Entry> = families.into_values().collect();
    let owners: Vec<Entry> = owners.into_values().filter(|e| !e.file.is_empty() || e.bytes.is_some()).collect();
    for e in families.iter().chain(&owners) {
        if e.file.is_empty() || e.bytes.is_none() {
            return Err(Error::Library {
                what: format!("{}: a family or owner entry without file and bytes", rel_join(dir, LIBRARY_FILE)),
            });
        }
        if e.file.contains("..") || e.file.starts_with('/') {
            return Err(Error::Library {
                what: format!("unsafe file name {:?}", e.file),
            });
        }
    }
    Ok(LibraryPlan {
        dir: dir.to_owned(),
        text,
        formats,
        families,
        owners,
    })
}

pub(crate) fn walk(root: &Path, rel: &str, files: &mut Vec<String>, dirs: &mut Vec<String>) -> Result<()> {
    let path = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
    let mut names: Vec<String> = Vec::new();
    for e in fs::read_dir(&path).map_err(|e| Error::io(path.display().to_string(), e))? {
        let e = e.map_err(|e| Error::io(path.display().to_string(), e))?;
        names.push(e.file_name().into_string().map_err(|_| Error::Library {
            what: format!("non-UTF-8 file name in {}", path.display()),
        })?);
    }
    names.sort();
    for n in names {
        let r = rel_join(rel, &n);
        let p = root.join(&r);
        let m = fs::symlink_metadata(&p).map_err(|e| Error::io(p.display().to_string(), e))?;
        if m.is_dir() {
            dirs.push(r.clone());
            walk(root, &r, files, dirs)?;
        } else if m.is_file() {
            files.push(r);
        } else {
            return Err(Error::Library {
                what: format!("{r}: not a regular file or directory"),
            });
        }
    }
    Ok(())
}

pub(crate) struct Budget {
    pub(crate) used: Mutex<u64>,
    pub(crate) cv: Condvar,
    pub(crate) limit: u64,
}

impl Budget {
    pub(crate) fn acquire(&self, want: u64) -> u64 {
        let want = want.min(self.limit);
        let mut used = self.used.lock().unwrap();
        while *used + want > self.limit {
            used = self.cv.wait(used).unwrap();
        }
        *used += want;
        want
    }
    pub(crate) fn release(&self, n: u64) {
        *self.used.lock().unwrap() -= n;
        self.cv.notify_all();
    }
}

pub(crate) fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = fs::File::create(path).map_err(|e| Error::io(path.display().to_string(), e))?;
    f.write_all(bytes).map_err(|e| Error::io(path.display().to_string(), e))?;
    set_mode(path, 0o644)
}

#[cfg(unix)]
pub(crate) fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| Error::io(path.display().to_string(), e))
}

#[cfg(not(unix))]
pub(crate) fn set_mode(_: &Path, _: u32) -> Result<()> {
    Ok(())
}

fn copy_file(src: &Path, dst: &Path) -> Result<FileResult> {
    let started = Instant::now();
    let mut input = fs::File::open(src).map_err(|e| Error::io(src.display().to_string(), e))?;
    let expected = input.metadata().map_err(|e| Error::io(src.display().to_string(), e))?.len();
    let mut output = fs::File::create(dst).map_err(|e| Error::io(dst.display().to_string(), e))?;
    let mut sha = Sha256::default();
    let mut buf = vec![0u8; 8 << 20];
    let mut total = 0u64;
    let mut head: Vec<u8> = Vec::new();
    loop {
        let n = input.read(&mut buf).map_err(|e| Error::io(src.display().to_string(), e))?;
        if n == 0 {
            break;
        }
        if head.len() < 64 {
            head.extend_from_slice(&buf[..n.min(64 - head.len())]);
        }
        sha.update(&buf[..n]);
        output.write_all(&buf[..n]).map_err(|e| Error::io(dst.display().to_string(), e))?;
        total += n as u64;
    }
    if total != expected {
        return Err(Error::Library {
            what: format!("{}: read {total} bytes, the file system reports {expected}", src.display()),
        });
    }
    drop(output);
    set_mode(dst, 0o644)?;
    let inner = if rustred::is_gzip(&head) {
        // Inspect the start of the decompressed stream as well.
        let mut d = flate2::read::GzDecoder::new(fs::File::open(src).map_err(|e| Error::io(src.display().to_string(), e))?);
        let mut h = vec![0u8; 64];
        let mut got = 0;
        while got < h.len() {
            match d.read(&mut h[got..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => got += n,
            }
        }
        h.truncate(got);
        h
    } else {
        Vec::new()
    };
    for h in [&head, &inner] {
        if let Some(what) = rustred::sniff_symbolica(h) {
            return Err(Error::Library {
                what: format!(
                    "{} holds a {what} that library.json does not list for conversion; refusing to copy it unconverted",
                    src.display()
                ),
            });
        }
    }
    let digest = sha.hex();
    Ok(FileResult {
        action: "copied",
        kind: "other".into(),
        in_bytes: total,
        out_bytes: total,
        in_sha256: digest.clone(),
        out_sha256: digest,
        gzip: false,
        stats: Stats::default(),
        seconds: started.elapsed().as_secs_f64(),
    })
}

fn convert_one(src: &Path, dst: &Path, expect_gzip: Option<bool>, expect_family: bool) -> Result<FileResult> {
    let started = Instant::now();
    let bytes = read(src)?;
    let expected = fs::metadata(src).map_err(|e| Error::io(src.display().to_string(), e))?.len();
    if bytes.len() as u64 != expected {
        return Err(Error::Library {
            what: format!("{}: read {} bytes, the file system reports {expected}", src.display(), bytes.len()),
        });
    }
    let in_sha256 = sha256_hex(&bytes);
    let mut stats = Stats::default();
    let (out, kind, gzip) = rustred::convert_file(&bytes, &mut stats)?;
    rustred::check_standalone(kind)?;
    if let Some(g) = expect_gzip
        && g != gzip
    {
        return Err(Error::Library {
            what: format!("{}: payload encoding in library.json does not match the file", src.display()),
        });
    }
    match (expect_family, kind) {
        (true, FileKind::Family) | (false, FileKind::Program(_)) => {}
        _ => {
            return Err(Error::Library {
                what: format!("{}: unexpected content {} for its library.json entry", src.display(), kind.name()),
            });
        }
    }
    let in_bytes = bytes.len() as u64;
    drop(bytes);
    write_file(dst, &out)?;
    Ok(FileResult {
        action: "converted",
        kind: kind.name(),
        in_bytes,
        out_bytes: out.len() as u64,
        in_sha256,
        out_sha256: sha256_hex(&out),
        gzip,
        stats,
        seconds: started.elapsed().as_secs_f64(),
    })
}

/// The conversion summary written as the report.
pub struct Report {
    pub json: Value,
}

fn manifest_edits(
    text: &[u8],
    lib_dirs: &BTreeMap<String, String>,
    results: &BTreeMap<String, FileResult>,
    what: &str,
) -> Result<(Vec<u8>, usize, usize)> {
    // libraries[k].directory, libraries[k].files[path].{bytes,sha256}
    let mut dirs: BTreeMap<usize, String> = BTreeMap::new();
    let mut fields: Vec<ManifestField> = Vec::new();
    json_edit::scan(text, &mut |p, raw, span| {
        if p.len() == 3
            && p[0].key() == Some("libraries")
            && p[2].key() == Some("directory")
            && let (Some(k), Some(d)) = (p[1].index(), json_edit::decode_string(raw))
        {
            dirs.insert(k, d);
        }
        if p.len() == 5
            && p[0].key() == Some("libraries")
            && p[2].key() == Some("files")
            && let (Some(k), Some(file), Some(field)) = (p[1].index(), p[3].key(), p[4].key())
        {
            fields.push((k, file.to_owned(), field.to_owned(), span, p.to_vec(), String::from_utf8_lossy(raw).into_owned()));
        }
    })?;
    let mut edits = Vec::new();
    let mut changes = Vec::new();
    let mut checked = 0;
    let mut listed: BTreeSet<String> = BTreeSet::new();
    for (k, file, field, span, path, raw) in fields {
        let Some(dir) = dirs.get(&k) else { continue };
        let Some(root) = lib_dirs.get(dir) else { continue };
        let rel = rel_join(root, &file);
        let Some(r) = results.get(&rel) else {
            return Err(Error::Library {
                what: format!("{what}: lists {dir}/{file}, which the input does not have"),
            });
        };
        listed.insert(rel.clone());
        match field.as_str() {
            "bytes" => {
                if raw != r.in_bytes.to_string() {
                    return Err(Error::Library {
                        what: format!("{what}: {dir}/{file} recorded as {raw} bytes, the input has {}", r.in_bytes),
                    });
                }
                if r.out_bytes != r.in_bytes {
                    edits.push((span, r.out_bytes.to_string()));
                    changes.push((path, json!(r.out_bytes)));
                }
            }
            "sha256" => {
                if raw != format!("\"{}\"", r.in_sha256) {
                    return Err(Error::Library {
                        what: format!("{what}: {dir}/{file} sha256 {raw} differs from the input {}", r.in_sha256),
                    });
                }
                checked += 1;
                if r.out_sha256 != r.in_sha256 {
                    edits.push((span, format!("\"{}\"", r.out_sha256)));
                    changes.push((path, json!(r.out_sha256)));
                }
            }
            _ => {}
        }
    }
    // Every file of a listed library must be in the manifest.
    for (dir, root) in lib_dirs {
        if !dirs.values().any(|d| d == dir) {
            return Err(Error::Library {
                what: format!("{what}: no libraries[] entry with directory {dir:?}"),
            });
        }
        for rel in results.keys() {
            let inside = root.is_empty() || rel.starts_with(&format!("{root}/"));
            if inside && !listed.contains(rel) {
                return Err(Error::Library {
                    what: format!("{what}: {rel} is not listed"),
                });
            }
        }
    }
    let n = edits.len();
    let edited = json_edit::apply(text, edits)?;
    json_edit::verify(text, &edited, &changes)?;
    Ok((edited, checked, n))
}

/// Update a `sha256sum` listing (`<64 hex> <space or *><path>` per line,
/// paths relative to its directory `dir`): every listed file must exist and
/// match its recorded input digest; converted files get their new digest;
/// every other byte is kept. Returns the text, digests checked and edited.
fn sums_edits(
    text: &[u8],
    dir: &str,
    results: &BTreeMap<String, FileResult>,
    what: &str,
) -> Result<(Vec<u8>, usize, usize)> {
    let text = std::str::from_utf8(text).map_err(|_| Error::Library {
        what: format!("{what}: not UTF-8"),
    })?;
    let mut out = String::with_capacity(text.len());
    let (mut checked, mut edited) = (0, 0);
    for line in text.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let bad = || Error::Library {
            what: format!("{what}: not a sha256sum line: {body:?}"),
        };
        let (digest, rest) = body.split_at_checked(64).ok_or_else(bad)?;
        let name = rest.strip_prefix("  ").or_else(|| rest.strip_prefix(" *")).ok_or_else(bad)?;
        if !digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) || name.is_empty() {
            return Err(bad());
        }
        let rel = rel_join(dir, name);
        let r = results.get(&rel).ok_or_else(|| Error::Library {
            what: format!("{what}: lists {name}, which the output does not have (or is listed before it is written)"),
        })?;
        if r.in_sha256 != digest {
            return Err(Error::Library {
                what: format!("{what}: records {digest} for {name}, the input has {}", r.in_sha256),
            });
        }
        checked += 1;
        if r.out_sha256 != r.in_sha256 {
            edited += 1;
        }
        out.push_str(&r.out_sha256);
        out.push_str(&line[64..]);
    }
    Ok((out.into_bytes(), checked, edited))
}

/// Convert the tree at `input` into `output` (which must not exist).
pub fn convert_tree(input: &Path, output: &Path, opts: &Options) -> Result<Report> {
    let started = Instant::now();
    if !input.is_dir() {
        return Err(Error::Library {
            what: format!("{} is not a directory", input.display()),
        });
    }
    if output.exists() {
        return Err(Error::Library {
            what: format!("{} exists; refusing to overwrite", output.display()),
        });
    }
    let name = output.file_name().and_then(|n| n.to_str()).ok_or_else(|| Error::Library {
        what: "output has no file name".into(),
    })?;
    let parent = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let tmp = parent.join(format!(".{name}.partial-{}", std::process::id()));
    if tmp.exists() {
        return Err(Error::Library {
            what: format!("{} exists", tmp.display()),
        });
    }

    // Libraries in the input.
    let release_manifest = !input.join(LIBRARY_FILE).is_file() && input.join(MANIFEST_FILE).is_file();
    let mut lib_dirs: BTreeMap<String, String> = BTreeMap::new(); // manifest directory -> input-relative root
    let roots: Vec<String> = if input.join(LIBRARY_FILE).is_file() {
        if let Some((_, _, d)) = &opts.manifest {
            lib_dirs.insert(d.clone(), String::new());
        }
        vec![String::new()]
    } else if release_manifest {
        let v: Value = serde_json::from_slice(&read(&input.join(MANIFEST_FILE))?)
            .map_err(|e| Error::Json { what: e.to_string() })?;
        let mut roots = Vec::new();
        for l in v.get("libraries").and_then(Value::as_array).into_iter().flatten() {
            let d = l.get("directory").and_then(Value::as_str).ok_or_else(|| Error::Library {
                what: "manifest.json: a library without directory".into(),
            })?;
            if d.contains("..") || d.starts_with('/') || !input.join(d).join(LIBRARY_FILE).is_file() {
                return Err(Error::Library {
                    what: format!("manifest.json: library directory {d:?} has no library.json"),
                });
            }
            lib_dirs.insert(d.to_owned(), d.to_owned());
            roots.push(d.to_owned());
        }
        roots
    } else {
        return Err(Error::Library {
            what: format!("{} has neither {LIBRARY_FILE} nor {MANIFEST_FILE}", input.display()),
        });
    };
    let plans: Vec<LibraryPlan> = roots.iter().map(|d| plan_library(input, d)).collect::<Result<_>>()?;

    let mut files = Vec::new();
    let mut dirs = Vec::new();
    walk(input, "", &mut files, &mut dirs)?;
    let file_set: BTreeSet<&str> = files.iter().map(String::as_str).collect();
    let mut convert: BTreeMap<String, Job> = BTreeMap::new();
    for (l, plan) in plans.iter().enumerate() {
        for (i, e) in plan.families.iter().enumerate() {
            convert.insert(rel_join(&plan.dir, &e.file), Job::Convert { lib: l, owner: None, family: Some(i) });
        }
        for (i, e) in plan.owners.iter().enumerate() {
            let rel = rel_join(&plan.dir, &e.file);
            if convert.insert(rel.clone(), Job::Convert { lib: l, owner: Some(i), family: None }).is_some() {
                return Err(Error::Library {
                    what: format!("{rel} listed twice"),
                });
            }
        }
    }
    for rel in convert.keys() {
        if !file_set.contains(rel.as_str()) {
            return Err(Error::Library {
                what: format!("{rel} is listed in library.json but missing from the input"),
            });
        }
    }
    let sums: Vec<String> = files
        .iter()
        .filter(|f| f.rsplit('/').next() == Some(SUMS_FILE))
        .cloned()
        .collect();
    let special: BTreeSet<String> = plans
        .iter()
        .map(|p| rel_join(&p.dir, LIBRARY_FILE))
        .chain(release_manifest.then(|| MANIFEST_FILE.to_owned()))
        .chain(sums.iter().cloned())
        .collect();
    let mut jobs: Vec<(String, Job, u64)> = Vec::new();
    for rel in &files {
        if special.contains(rel) {
            continue;
        }
        let size = fs::metadata(input.join(rel)).map_err(|e| Error::io(rel.clone(), e))?.len();
        let job = convert.get(rel).cloned().unwrap_or(Job::Copy);
        let estimate = match &job {
            Job::Copy => 16 << 20,
            Job::Convert { .. } => {
                let mut head = [0u8; 2];
                let mut tail = [0u8; 4];
                let mut f = fs::File::open(input.join(rel)).map_err(|e| Error::io(rel.clone(), e))?;
                let _ = f.read_exact(&mut head);
                let isize = if size >= 18 && head == [0x1f, 0x8b] {
                    use std::io::Seek;
                    f.seek(std::io::SeekFrom::End(-4)).map_err(|e| Error::io(rel.clone(), e))?;
                    f.read_exact(&mut tail).map_err(|e| Error::io(rel.clone(), e))?;
                    u32::from_le_bytes(tail) as u64
                } else {
                    0
                };
                if isize > 0 { 2 * size + 2 * isize.max(4 * size) } else { 3 * size + (1 << 20) }
            }
        };
        jobs.push((rel.clone(), job, estimate));
    }
    // Largest first for balance; ties by path for a stable schedule.
    jobs.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));

    fs::create_dir(&tmp).map_err(|e| Error::io(tmp.display().to_string(), e))?;
    let result = (|| -> Result<Report> {
        set_mode(&tmp, 0o755)?;
        for d in &dirs {
            let p = tmp.join(d);
            fs::create_dir(&p).map_err(|e| Error::io(p.display().to_string(), e))?;
            set_mode(&p, 0o755)?;
        }
        let budget = Budget {
            used: Mutex::new(0),
            cv: Condvar::new(),
            limit: opts.memory_budget.max(64 << 20),
        };
        let next = AtomicUsize::new(0);
        let abort = AtomicBool::new(false);
        let results: Mutex<BTreeMap<String, FileResult>> = Mutex::new(BTreeMap::new());
        let first_error: Mutex<Option<Error>> = Mutex::new(None);
        let workers = opts.workers.max(1);
        std::thread::scope(|s| {
            for _ in 0..workers {
                std::thread::Builder::new()
                    .stack_size(32 << 20)
                    .spawn_scoped(s, || {
                        loop {
                            if abort.load(Ordering::Relaxed) {
                                break;
                            }
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some((rel, job, estimate)) = jobs.get(i) else { break };
                            let held = budget.acquire(*estimate);
                            let src = input.join(rel);
                            let dst = tmp.join(rel);
                            let r = match job {
                                Job::Copy => copy_file(&src, &dst),
                                Job::Convert { lib, owner, family } => {
                                    let plan = &plans[*lib];
                                    let gzip = owner.map(|o| plan.owners[o].encoding.as_deref() == Some("gzip"));
                                    convert_one(&src, &dst, gzip, family.is_some())
                                }
                            };
                            budget.release(held);
                            match r {
                                Ok(r) => {
                                    results.lock().unwrap().insert(rel.clone(), r);
                                }
                                Err(e) => {
                                    abort.store(true, Ordering::Relaxed);
                                    first_error.lock().unwrap().get_or_insert(e.in_file(rel.clone()));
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
        let mut results = results.into_inner().unwrap();

        // library.json edits.
        for plan in &plans {
            let rel = rel_join(&plan.dir, LIBRARY_FILE);
            let mut edits = Vec::new();
            let mut changes = Vec::new();
            for (p, span, v) in &plan.formats {
                if v == "6" {
                    edits.push((span.clone(), "11".to_owned()));
                    changes.push((p.clone(), json!(11)));
                }
            }
            for e in plan.families.iter().chain(&plan.owners) {
                let file = rel_join(&plan.dir, &e.file);
                let r = &results[&file];
                let (recorded, span, path) = e.bytes.as_ref().unwrap();
                if *recorded != r.in_bytes {
                    return Err(Error::Library {
                        what: format!("{rel}: records {recorded} bytes for {file}, the input has {}", r.in_bytes),
                    });
                }
                if r.out_bytes != r.in_bytes {
                    edits.push((span.clone(), r.out_bytes.to_string()));
                    changes.push((path.clone(), json!(r.out_bytes)));
                }
            }
            let edited = json_edit::apply(&plan.text, edits)?;
            json_edit::verify(&plan.text, &edited, &changes)?;
            write_file(&tmp.join(&rel), &edited)?;
            results.insert(
                rel,
                FileResult {
                    action: "rewritten",
                    kind: "library.json".into(),
                    in_bytes: plan.text.len() as u64,
                    out_bytes: edited.len() as u64,
                    in_sha256: sha256_hex(&plan.text),
                    out_sha256: sha256_hex(&edited),
                    gzip: false,
                    stats: Stats::default(),
                    seconds: 0.0,
                },
            );
        }

        // SHA256SUMS listings (after library.json, before manifest.json, which may list them).
        let mut sums_report = Vec::new();
        for rel in &sums {
            let text = read(&input.join(rel))?;
            let dir = rel.rsplit_once('/').map_or("", |(d, _)| d);
            let (edited, checked, n) = sums_edits(&text, dir, &results, rel)?;
            write_file(&tmp.join(rel), &edited)?;
            sums_report.push(json!({"file": rel, "digests_checked": checked, "digests_edited": n}));
            results.insert(
                rel.clone(),
                FileResult {
                    action: "rewritten",
                    kind: SUMS_FILE.into(),
                    in_bytes: text.len() as u64,
                    out_bytes: edited.len() as u64,
                    in_sha256: sha256_hex(&text),
                    out_sha256: sha256_hex(&edited),
                    gzip: false,
                    stats: Stats::default(),
                    seconds: 0.0,
                },
            );
        }

        // Manifests.
        let mut manifest_report = Value::Null;
        if release_manifest {
            let text = read(&input.join(MANIFEST_FILE))?;
            let (edited, checked, n) = manifest_edits(&text, &lib_dirs, &results, MANIFEST_FILE)?;
            write_file(&tmp.join(MANIFEST_FILE), &edited)?;
            manifest_report = json!({"file": MANIFEST_FILE, "digests_checked": checked, "values_edited": n,
                "in_sha256": sha256_hex(&text), "out_sha256": sha256_hex(&edited)});
            results.insert(
                MANIFEST_FILE.to_owned(),
                FileResult {
                    action: "rewritten",
                    kind: "manifest.json".into(),
                    in_bytes: text.len() as u64,
                    out_bytes: edited.len() as u64,
                    in_sha256: sha256_hex(&text),
                    out_sha256: sha256_hex(&edited),
                    gzip: false,
                    stats: Stats::default(),
                    seconds: 0.0,
                },
            );
        }
        let mut external = None;
        if let Some((min, mout, _)) = &opts.manifest {
            if mout.exists() {
                return Err(Error::Library {
                    what: format!("{} exists; refusing to overwrite", mout.display()),
                });
            }
            let text = read(min)?;
            let (edited, checked, n) = manifest_edits(&text, &lib_dirs, &results, &min.display().to_string())?;
            manifest_report = json!({"file": min.display().to_string(), "output": mout.display().to_string(),
                "digests_checked": checked, "values_edited": n,
                "in_sha256": sha256_hex(&text), "out_sha256": sha256_hex(&edited)});
            external = Some((mout.clone(), edited));
        }

        // The output tree must hold exactly the planned files with their sizes.
        let mut out_files = Vec::new();
        let mut out_dirs = Vec::new();
        walk(&tmp, "", &mut out_files, &mut out_dirs)?;
        out_files.sort();
        let expected: Vec<&String> = results.keys().collect();
        if out_files.iter().collect::<Vec<_>>() != expected || out_dirs != dirs || files.len() != results.len() {
            return Err(Error::Library {
                what: "output tree differs from the input's file list".into(),
            });
        }
        for (rel, r) in &results {
            let n = fs::metadata(tmp.join(rel)).map_err(|e| Error::io(rel.clone(), e))?.len();
            if n != r.out_bytes {
                return Err(Error::Library {
                    what: format!("{rel}: wrote {n} bytes, expected {}", r.out_bytes),
                });
            }
        }

        let mut totals = Stats::default();
        let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
        let (mut in_total, mut out_total) = (0u64, 0u64);
        let mut file_rows = Vec::new();
        for (rel, r) in &results {
            totals.add(&r.stats);
            *counts.entry(r.action).or_default() += 1;
            in_total += r.in_bytes;
            out_total += r.out_bytes;
            file_rows.push(json!({
                "path": rel, "action": r.action, "kind": r.kind, "gzip": r.gzip,
                "in_bytes": r.in_bytes, "out_bytes": r.out_bytes,
                "in_sha256": r.in_sha256, "out_sha256": r.out_sha256,
                "seconds": (r.seconds * 1000.0).round() / 1000.0,
                "states": r.stats.states, "atoms": r.stats.atoms, "nodes": r.stats.nodes,
                "inline_integers": r.stats.inline_integers, "pow_flags": r.stats.pow_flags,
                "floats": r.stats.floats, "rat_polys": r.stats.rat_polys,
                "rat_polys_unverified": r.stats.rat_polys_unverified,
            }));
        }
        let json = json!({
            "schema": REPORT_SCHEMA,
            "tool": {"name": "symbolica-migrate", "version": env!("CARGO_PKG_VERSION"),
                     "git_commit": option_env!("RUSTRED_BUILD_GIT_COMMIT")},
            "from": {"symbolica_save_format": 6, "atom_storage_format": 1},
            "to": {"symbolica_save_format": 11, "atom_storage_format": 6},
            "input": input.display().to_string(),
            "output": output.display().to_string(),
            "workers": workers,
            "memory_budget_bytes": opts.memory_budget,
            "files": {"total": results.len(), "converted": counts.get("converted").copied().unwrap_or(0),
                      "copied": counts.get("copied").copied().unwrap_or(0),
                      "rewritten": counts.get("rewritten").copied().unwrap_or(0)},
            "bytes": {"input": in_total, "output": out_total},
            "symbolica": {"states": totals.states, "atoms": totals.atoms, "nodes": totals.nodes,
                          "inline_integers": totals.inline_integers, "pow_flags": totals.pow_flags,
                          "floats": totals.floats, "rat_polys": totals.rat_polys,
                          "rat_polys_unverified": totals.rat_polys_unverified,
                          "atom_bytes_in": totals.atom_bytes_in, "atom_bytes_out": totals.atom_bytes_out},
            "manifest": manifest_report,
            "sha256sums": sums_report,
            "wall_seconds": (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
            "peak_rss_kib": peak_rss_kib(),
            "entries": file_rows,
        });
        if let Some((mout, edited)) = external {
            write_file(&mout, &edited)?;
        }
        Ok(Report { json })
    })();
    match result {
        Ok(report) => {
            fs::rename(&tmp, output).map_err(|e| Error::io(output.display().to_string(), e))?;
            Ok(report)
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            Err(e)
        }
    }
}

/// VmHWM of this process (Linux), for the report.
pub fn peak_rss_kib() -> Option<u64> {
    let s = fs::read_to_string("/proc/self/status").ok()?;
    s.lines()
        .find(|l| l.starts_with("VmHWM:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(i: &str, o: &str) -> FileResult {
        FileResult {
            action: "converted",
            kind: "family".into(),
            in_bytes: 1,
            out_bytes: 1,
            in_sha256: i.repeat(64),
            out_sha256: o.repeat(64),
            gzip: false,
            stats: Stats::default(),
            seconds: 0.0,
        }
    }

    #[test]
    fn sha256sums_get_new_digests_and_refuse_mismatches() {
        let mut r = BTreeMap::new();
        r.insert("lib/families/a.rrbin".to_owned(), result("a", "b"));
        r.insert("lib/census.json".to_owned(), result("c", "c"));
        let text = format!("{}  families/a.rrbin\n{} *census.json\n", "a".repeat(64), "c".repeat(64));
        let (out, checked, edited) = sums_edits(text.as_bytes(), "lib", &r, "SHA256SUMS").unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("{}  families/a.rrbin\n{} *census.json\n", "b".repeat(64), "c".repeat(64))
        );
        assert_eq!((checked, edited), (2, 1));
        // A recorded digest that is not the input's, a missing file, a bad line.
        for bad in [
            format!("{}  families/a.rrbin\n", "d".repeat(64)),
            format!("{}  families/missing.rrbin\n", "a".repeat(64)),
            format!("{} families/a.rrbin\n", "a".repeat(64)),
            format!("{}  families/a.rrbin\n", "A".repeat(64)),
        ] {
            assert!(sums_edits(bad.as_bytes(), "lib", &r, "SHA256SUMS").is_err(), "{bad}");
        }
    }
}
