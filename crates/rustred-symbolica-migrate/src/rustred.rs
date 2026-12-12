//! RustRed containers that carry Symbolica bytes.
//!
//! - Family files (`families/*.rrbin`): magic `RRPFAM1\n`, three sections of
//!   u64 length + bytes: Symbolica state, coefficient table, bincode family
//!   record (strings and integers only, copied).
//! - Binary programs (`RRPBIN\r\n`, owners, rule tables, catalogues): u32
//!   version 1, u8 kind, u8 wire width 8, u16 0, u32 section count, then per
//!   section u16 tag (strictly increasing), u16 0, u64 length, bytes. Tags:
//!   1 state, 2 coefficient table, 3 family record and 4 program (RustRed
//!   encodings, copied), 7 value table (kind 3). Kinds 1, 2, 3, 4 and 6 are
//!   handled; any other kind, and sections 5, 6 or unknown tags, are refused.
//!   Kind 6 (domain-rule overlays) names its base owner by blake3 and is
//!   converted only within its saved application ([`overlay_base_digest_at`]).
//! - Coefficient tables: native (u64 count, then u64 length + atom record
//!   each) or factored (`RRFCTAB\xff`, u32 version 1, varint template count,
//!   varint length + atom record each, then RustRed's own polynomial
//!   dictionary and parts, copied).
//! - Value tables (kind 3): as a native coefficient table.
//! - Saved-application terminal maps (`RR-APPLY-MAPS-01`): see [`crate::maps`].
//!
//! Every file may be gzip-compressed (owner payloads with
//! `"encoding": "gzip"`); it is re-compressed with flate2 at level 6, as
//! RustRed writes it, with a fixed header (no name, mtime 0).

use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::GzDecoder;

use crate::atom::{Context, Stats};
use crate::cursor::{Cursor, write_varint};
use crate::error::{Error, Result};
use crate::state::{self, STATE_MAGIC};

pub const FAMILY_MAGIC: &[u8; 8] = b"RRPFAM1\n";
pub const PROGRAM_MAGIC: &[u8; 8] = b"RRPBIN\r\n";
pub const CENSUS_MAGIC: &[u8; 8] = b"RRPCEN1\n";
pub const FACTORED_MAGIC: &[u8; 8] = b"RRFCTAB\xff";
const FACTORED_VERSION: u32 = 1;
const PROGRAM_VERSION: u32 = 1;
const NATIVE_HEADER: usize = 9;
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// What a file was recognized as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Family,
    Program(u8),
    Maps,
    RawState,
}

impl FileKind {
    pub fn name(self) -> String {
        match self {
            FileKind::Family => "family".into(),
            FileKind::Program(k) => format!("program-kind-{k}"),
            FileKind::Maps => "terminal-maps".into(),
            FileKind::RawState => "symbolica-stream".into(),
        }
    }
}

pub fn is_gzip(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[..2] == GZIP_MAGIC
}

/// Decompress exactly one gzip member; anything after it is refused.
pub fn gunzip(bytes: &[u8], hint: usize) -> Result<Vec<u8>> {
    let mut reader = std::io::Cursor::new(bytes);
    let mut out = Vec::with_capacity(hint);
    {
        let mut d = GzDecoder::new(&mut reader);
        d.read_to_end(&mut out)
            .map_err(|e| Error::malformed(format!("gzip: {e}"), 0))?;
    }
    let used = reader.position() as usize;
    if used != bytes.len() {
        return Err(Error::TrailingBytes {
            what: "gzip member",
            count: bytes.len() - used,
        });
    }
    Ok(out)
}

/// Compress as RustRed's payload writer (level 6), with a fixed header.
pub fn gzip(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut e = flate2::GzBuilder::new()
        .mtime(0)
        .write(Vec::with_capacity(bytes.len() / 4), Compression::new(6));
    e.write_all(bytes)
        .map_err(|e| Error::malformed(format!("gzip: {e}"), 0))?;
    e.finish().map_err(|e| Error::malformed(format!("gzip: {e}"), 0))
}

/// Uncompressed size recorded in a gzip trailer (modulo 2^32).
pub fn gzip_isize(bytes: &[u8]) -> Option<u64> {
    (bytes.len() >= 18).then(|| u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap()) as u64)
}

/// Convert a coefficient table (native or factored).
pub fn convert_coefficient_table(src: &[u8], ctx: &Context, out: &mut Vec<u8>, stats: &mut Stats) -> Result<()> {
    if src.len() >= 8 && &src[..8] == FACTORED_MAGIC {
        let mut c = Cursor::new(src, "factored coefficient table");
        c.take(8)?;
        let version = c.u32()?;
        if version != FACTORED_VERSION {
            return Err(Error::UnsupportedContainer {
                what: format!("factored coefficient table version {version}"),
            });
        }
        out.extend_from_slice(&src[..12]);
        let n = c.varint()?;
        write_varint(out, n);
        for _ in 0..c.count(n, 1 + NATIVE_HEADER + 1)? {
            let at = c.pos();
            let len = c.varint()?;
            let len = c.count(len, 1)?;
            if len <= NATIVE_HEADER {
                return Err(Error::malformed("invalid template frame", at));
            }
            let frame = c.take(len)?;
            let mut rec = Vec::with_capacity(len);
            let used = state::transcode_record(frame, ctx, &mut rec, stats)?;
            if used != len {
                return Err(Error::TrailingBytes {
                    what: "template frame",
                    count: len - used,
                });
            }
            write_varint(out, rec.len() as u64);
            out.extend_from_slice(&rec);
        }
        // Dictionary and parts: RustRed's own integers and polynomials.
        out.extend_from_slice(&src[c.pos()..]);
        return Ok(());
    }
    convert_frame_table(src, ctx, out, stats, "coefficient table")
}

/// A native table: u64 count, then u64 frame length + atom record each.
pub fn convert_frame_table(
    src: &[u8],
    ctx: &Context,
    out: &mut Vec<u8>,
    stats: &mut Stats,
    what: &'static str,
) -> Result<()> {
    let mut c = Cursor::new(src, what);
    let n = c.u64()?;
    out.extend_from_slice(&n.to_le_bytes());
    for _ in 0..c.count(n, 8 + NATIVE_HEADER + 1)? {
        let at = c.pos();
        let frame = c.take_u64_len()?;
        if frame.len() <= NATIVE_HEADER {
            return Err(Error::malformed("invalid native atom frame", at));
        }
        let len_at = out.len();
        out.extend_from_slice(&[0; 8]);
        let used = state::transcode_record(frame, ctx, out, stats)?;
        if used != frame.len() {
            return Err(Error::TrailingBytes {
                what: "native atom frame",
                count: frame.len() - used,
            });
        }
        let len = (out.len() - len_at - 8) as u64;
        out[len_at..len_at + 8].copy_from_slice(&len.to_le_bytes());
    }
    if c.remaining() != 0 {
        return Err(Error::TrailingBytes {
            what,
            count: c.remaining(),
        });
    }
    Ok(())
}

/// `families/*.rrbin`.
pub fn convert_family(src: &[u8], stats: &mut Stats) -> Result<Vec<u8>> {
    let mut c = Cursor::new(src, "family file");
    if c.take(8).ok() != Some(&FAMILY_MAGIC[..]) {
        return Err(Error::BadMagic { what: "RustRed family file" });
    }
    let state_src = c.take_u64_len()?;
    let table = c.take_u64_len()?;
    let record = c.take_u64_len()?;
    if c.remaining() != 0 {
        return Err(Error::TrailingBytes {
            what: "family file sections",
            count: c.remaining(),
        });
    }
    let mut st = Vec::with_capacity(state_src.len());
    let summary = state::transcode_state_section(state_src, &mut st, stats)?;
    let mut tb = Vec::with_capacity(table.len());
    convert_coefficient_table(table, &state::context(&summary), &mut tb, stats)?;
    let mut out = Vec::with_capacity(src.len());
    out.extend_from_slice(FAMILY_MAGIC);
    for s in [&st[..], &tb[..], record] {
        out.extend_from_slice(&(s.len() as u64).to_le_bytes());
        out.extend_from_slice(s);
    }
    Ok(out)
}

/// `RRPBIN` binary programs.
pub fn convert_program(src: &[u8], stats: &mut Stats) -> Result<Vec<u8>> {
    let mut c = Cursor::new(src, "binary program");
    if c.take(8).ok() != Some(&PROGRAM_MAGIC[..]) {
        return Err(Error::BadMagic { what: "RustRed binary program" });
    }
    let version = c.u32()?;
    if version != PROGRAM_VERSION {
        return Err(Error::UnsupportedContainer {
            what: format!("binary program version {version}"),
        });
    }
    let kind = c.u8()?;
    if !matches!(kind, 1 | 2 | 3 | 4 | 6) {
        return Err(Error::UnsupportedContainer {
            what: format!("binary program kind {kind} (not found in any format-6 artifact; layout unverified)"),
        });
    }
    let width = c.u8()?;
    let reserved = c.u16()?;
    if width != 8 || reserved != 0 {
        return Err(Error::malformed("invalid binary program header", 13));
    }
    let count = c.u32()? as u64;
    let count = c.count(count, 12)?;
    let mut out = Vec::with_capacity(src.len());
    out.extend_from_slice(&src[..20]);
    let mut previous = 0u16;
    let mut ctx: Option<Context> = None;
    for _ in 0..count {
        let at = c.pos();
        let tag = c.u16()?;
        let flags = c.u16()?;
        if tag == 0 || tag <= previous || flags != 0 {
            return Err(Error::malformed("section tags must be nonzero, increasing, unflagged", at));
        }
        previous = tag;
        let bytes = c.take_u64_len()?;
        let mut converted = Vec::with_capacity(bytes.len());
        let need_state = || {
            Error::UnsupportedContainer {
                what: format!("section {tag} without a Symbolica state section"),
            }
        };
        match tag {
            1 => {
                let summary = state::transcode_state_section(bytes, &mut converted, stats)?;
                ctx = Some(state::context(&summary));
            }
            2 => convert_coefficient_table(bytes, ctx.as_ref().ok_or_else(need_state)?, &mut converted, stats)?,
            3 | 4 => converted.extend_from_slice(bytes),
            7 if kind == 3 => convert_frame_table(
                bytes,
                ctx.as_ref().ok_or_else(need_state)?,
                &mut converted,
                stats,
                "value table",
            )?,
            _ => {
                return Err(Error::UnsupportedContainer {
                    what: format!("section {tag} in a kind-{kind} binary program"),
                });
            }
        }
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(converted.len() as u64).to_le_bytes());
        out.extend_from_slice(&converted);
    }
    if c.remaining() != 0 {
        return Err(Error::TrailingBytes {
            what: "binary program sections",
            count: c.remaining(),
        });
    }
    Ok(out)
}

/// `RRPBIN` kind of domain-rule overlays (RustRed `BinaryProgramKind::DomainRules`).
pub const DOMAIN_RULES_KIND: u8 = 6;
/// Schema of an overlay's program record (RustRed `domain_overlay/model.rs`).
pub const DOMAIN_RULES_SCHEMA: &str = "rustred.partial-domain-rules.binary.v1";

/// A domain-rule overlay names its base owner by the blake3 of the owner's
/// native payload: its program section (tag 4) is a bincode `DomainRecord`
/// that starts with the schema string, then those 32 bytes. Conversion
/// changes the owner's bytes, so an overlay is converted only together with
/// its owner ([`crate::saved_app`]), which rebinds the digest; converted on
/// its own it would name a payload that no longer exists. Returns the offset
/// of the 32 digest bytes in `program` (an uncompressed binary program).
pub fn overlay_base_digest_at(program: &[u8]) -> Result<usize> {
    let mut c = Cursor::new(program, "domain-rule overlay");
    if c.take(8).ok() != Some(&PROGRAM_MAGIC[..]) {
        return Err(Error::BadMagic { what: "RustRed binary program" });
    }
    c.take(4)?;
    let kind = c.u8()?;
    if kind != DOMAIN_RULES_KIND {
        return Err(Error::UnsupportedContainer {
            what: format!("binary program kind {kind} is no domain-rule overlay"),
        });
    }
    c.take(3)?;
    let count = c.u32()? as u64;
    for _ in 0..c.count(count, 12)? {
        let tag = c.u16()?;
        c.u16()?;
        let start = c.pos() + 8;
        let bytes = c.take_u64_len()?;
        if tag == 4 {
            let mut r = Cursor::new(bytes, "domain-rule overlay record");
            let n = crate::maps::len(&mut r, 1)?;
            let schema = r.take(n)?;
            if schema != DOMAIN_RULES_SCHEMA.as_bytes() {
                return Err(Error::UnsupportedContainer {
                    what: format!(
                        "domain-rule overlay record schema {:?}",
                        String::from_utf8_lossy(&schema[..schema.len().min(80)])
                    ),
                });
            }
            let at = r.pos();
            r.take(32)?;
            return Ok(start + at);
        }
    }
    Err(Error::malformed("domain-rule overlay without a program section", 0))
}

/// Refuse what must not be converted on its own: a domain-rule overlay
/// (see [`overlay_base_digest_at`]). Used by the `file` and `library` modes.
pub fn check_standalone(kind: FileKind) -> Result<()> {
    if kind == FileKind::Program(DOMAIN_RULES_KIND) {
        return Err(Error::UnsupportedContainer {
            what: "domain-rule overlay (binary program kind 6): it names its base owner by the owner's blake3; \
                   convert it with its saved application (saved-application mode)"
                .into(),
        });
    }
    Ok(())
}

/// Recognize and convert one RustRed or Symbolica file (gzip handled).
/// Returns the converted bytes, what the file is and whether it was gzip.
pub fn convert_file(src: &[u8], stats: &mut Stats) -> Result<(Vec<u8>, FileKind, bool)> {
    if is_gzip(src) {
        let hint = gzip_isize(src).unwrap_or(0) as usize;
        let inner = gunzip(src, hint)?;
        let (converted, kind) = convert_plain(&inner, stats)?;
        drop(inner);
        return Ok((gzip(&converted)?, kind, true));
    }
    let (converted, kind) = convert_plain(src, stats)?;
    Ok((converted, kind, false))
}

fn convert_plain(src: &[u8], stats: &mut Stats) -> Result<(Vec<u8>, FileKind)> {
    if src.starts_with(FAMILY_MAGIC) {
        return Ok((convert_family(src, stats)?, FileKind::Family));
    }
    if src.starts_with(PROGRAM_MAGIC) {
        let kind = src.get(12).copied().unwrap_or(0);
        return Ok((convert_program(src, stats)?, FileKind::Program(kind)));
    }
    if src.starts_with(crate::maps::MAPS_MAGIC) {
        return Ok((crate::maps::convert_maps(src, stats)?, FileKind::Maps));
    }
    if let Some(what) = unsupported_symbolica(src) {
        return Err(Error::UnsupportedContainer {
            what: format!("{what}: carries Symbolica data in a layout this converter does not handle"),
        });
    }
    if src.len() >= 4 && u32::from_le_bytes(src[..4].try_into().unwrap()) == STATE_MAGIC {
        let (out, _, s) = crate::stream::convert_blob(src, None)?;
        stats.add(&s);
        return Ok((out, FileKind::RawState));
    }
    Err(Error::UnsupportedContainer {
        what: "neither a RustRed family file, a binary program nor a Symbolica stream".into(),
    })
}

/// One piece of Symbolica data in a RustRed file.
#[derive(Clone, Copy, Debug)]
pub enum Part<'a> {
    /// A state export (`State::export_partial`).
    State(&'a [u8]),
    /// An atom record (format byte, u64 length, atom), to be read with the
    /// map of the state before it.
    Record(&'a [u8]),
}

fn frame_parts<'a>(src: &'a [u8], parts: &mut Vec<Part<'a>>) -> Result<()> {
    let mut c = Cursor::new(src, "native table");
    let n = c.u64()?;
    for _ in 0..c.count(n, 8 + NATIVE_HEADER + 1)? {
        parts.push(Part::Record(c.take_u64_len()?));
    }
    Ok(())
}

pub(crate) fn table_parts<'a>(src: &'a [u8], parts: &mut Vec<Part<'a>>) -> Result<()> {
    if !src.starts_with(FACTORED_MAGIC) {
        return frame_parts(src, parts);
    }
    let mut c = Cursor::new(src, "factored coefficient table");
    c.take(12)?;
    let n = c.varint()?;
    for _ in 0..c.count(n, 1 + NATIVE_HEADER + 1)? {
        let len = c.varint()?;
        let len = c.count(len, 1)?;
        parts.push(Part::Record(c.take(len)?));
    }
    Ok(())
}

/// The Symbolica pieces of an uncompressed family file or binary program, in
/// file order, for verification tools that import them with their own
/// Symbolica (the converter's checks are not repeated here).
pub fn symbolica_parts(src: &[u8]) -> Result<Vec<Part<'_>>> {
    let mut parts = Vec::new();
    if src.starts_with(FAMILY_MAGIC) {
        let mut c = Cursor::new(src, "family file");
        c.take(8)?;
        parts.push(Part::State(c.take_u64_len()?));
        table_parts(c.take_u64_len()?, &mut parts)?;
        return Ok(parts);
    }
    if src.starts_with(PROGRAM_MAGIC) {
        let mut c = Cursor::new(src, "binary program");
        c.take(16)?;
        let count = c.u32()?;
        for _ in 0..count {
            let tag = c.u16()?;
            c.u16()?;
            let bytes = c.take_u64_len()?;
            match tag {
                1 => parts.push(Part::State(bytes)),
                2 => table_parts(bytes, &mut parts)?,
                7 => frame_parts(bytes, &mut parts)?,
                _ => {}
            }
        }
        return Ok(parts);
    }
    if src.starts_with(crate::maps::MAPS_MAGIC) {
        return crate::maps::maps_parts(src);
    }
    Err(Error::UnsupportedContainer {
        what: "neither a RustRed family file, a binary program nor terminal maps".into(),
    })
}

/// RustRed containers that embed Symbolica bytes (a state export and native
/// coefficient table) in a layout the converter does not handle: runtime
/// caches and proof artifacts, none of them shipped in a format-6 release
/// (`RR-CACHE-FILE-01` only in a provenance copy). Refused, never copied.
const UNSUPPORTED: [(&[u8], &str); 4] = [
    (b"RR-CACHE-FILE-01", "RustRed saved-application cache file"),
    (b"RR-CACHE-CHNK-01", "RustRed application cache chunk"),
    (b"RR-APPLY-LAYER-01", "RustRed saved-application layer table"),
    (b"RRPROOF\0", "RustRed foundry proof artifact"),
];

fn unsupported_symbolica(head: &[u8]) -> Option<&'static str> {
    UNSUPPORTED.iter().find(|(m, _)| head.starts_with(m)).map(|(_, w)| *w)
}

/// Whether the first bytes announce Symbolica data this converter would
/// have to convert (used to refuse copying such files unconverted).
pub fn sniff_symbolica(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(FAMILY_MAGIC) {
        Some("RustRed family file")
    } else if head.starts_with(PROGRAM_MAGIC) {
        Some("RustRed binary program")
    } else if head.starts_with(FACTORED_MAGIC) {
        Some("factored coefficient table")
    } else if head.starts_with(crate::maps::MAPS_MAGIC) {
        Some("RustRed compact terminal maps")
    } else if let Some(what) = unsupported_symbolica(head) {
        Some(what)
    } else if head.len() >= 4 && u32::from_le_bytes(head[..4].try_into().unwrap()) == STATE_MAGIC {
        Some("Symbolica state export")
    } else {
        None
    }
}
