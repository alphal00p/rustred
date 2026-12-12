//! RustRed saved-application terminal maps (`RR-APPLY-MAPS-01`, the
//! `terminal_maps` / `terminal_layer` payloads of `application.json`).
//!
//! Layout: the 16-byte magic, then one bincode record (standard
//! configuration: variable-length integers, little endian)
//!
//! ```text
//! Record { families: Vec<(String, NativeFamilyRecord)>,
//!          rows: Vec<(Key, Vec<(Key, u32)>, Vec<u32>)>,
//!          remaining: Vec<Key>,
//!          state: Vec<u8>,      // Symbolica State::export_partial
//!          atoms: Vec<u8> }     // native coefficient table
//! Key { family: u32, powers: Vec<i64> }
//! NativeFamilyRecord { name: String, loop_momenta, external_momenta,
//!          parameters: Vec<String>, dimension: u32,
//!          denominators: Vec<{ constant: u32, coefficients: Vec<u32> }>,
//!          external_gram: Vec<Vec<u32>>, power_shifts: Vec<u32> }
//! ```
//!
//! (RustRed `saved_application/codec.rs`, `persistence/family.rs`). Only the
//! last two fields carry Symbolica bytes; the families, rows and remaining
//! keys refer to coefficients by table index and are copied byte for byte.
//! The two converted fields get new bincode lengths, written as bincode
//! writes them (the shortest form).

use crate::atom::Stats;
use crate::cursor::Cursor;
use crate::error::{Error, Result};
use crate::rustred::{Part, convert_coefficient_table, table_parts};
use crate::state;

pub const MAPS_MAGIC: &[u8; 16] = b"RR-APPLY-MAPS-01";

/// A bincode varint (`< 251` inline, `251` u16, `252` u32, `253` u64).
pub(crate) fn uvar(c: &mut Cursor, max: u64) -> Result<u64> {
    let at = c.pos();
    let v = match c.u8()? {
        b @ 0..=250 => u64::from(b),
        251 => u64::from(c.u16()?),
        252 => u64::from(c.u32()?),
        253 => c.u64()?,
        t => return Err(Error::malformed(format!("bincode integer tag {t}"), at)),
    };
    if v > max {
        return Err(Error::malformed("bincode integer out of range", at));
    }
    Ok(v)
}

/// Write a bincode varint in its shortest form.
fn put_uvar(out: &mut Vec<u8>, v: u64) {
    if v < 251 {
        out.push(v as u8);
    } else if v <= u64::from(u16::MAX) {
        out.push(251);
        out.extend_from_slice(&(v as u16).to_le_bytes());
    } else if v <= u64::from(u32::MAX) {
        out.push(252);
        out.extend_from_slice(&(v as u32).to_le_bytes());
    } else {
        out.push(253);
        out.extend_from_slice(&v.to_le_bytes());
    }
}

/// A collection length whose elements take at least `min_bytes` each.
pub(crate) fn len(c: &mut Cursor, min_bytes: usize) -> Result<usize> {
    let n = uvar(c, u64::MAX)?;
    c.count(n, min_bytes)
}

fn u32v(c: &mut Cursor) -> Result<()> {
    uvar(c, u64::from(u32::MAX)).map(drop)
}

fn string(c: &mut Cursor) -> Result<()> {
    let at = c.pos();
    let n = len(c, 1)?;
    std::str::from_utf8(c.take(n)?).map_err(|_| Error::malformed("bincode string is not UTF-8", at))?;
    Ok(())
}

fn strings(c: &mut Cursor) -> Result<()> {
    for _ in 0..len(c, 1)? {
        string(c)?;
    }
    Ok(())
}

fn u32s(c: &mut Cursor) -> Result<()> {
    for _ in 0..len(c, 1)? {
        u32v(c)?;
    }
    Ok(())
}

fn key(c: &mut Cursor) -> Result<()> {
    u32v(c)?;
    for _ in 0..len(c, 1)? {
        uvar(c, u64::MAX)?; // i64, zigzag
    }
    Ok(())
}

fn family_record(c: &mut Cursor) -> Result<()> {
    string(c)?; // name
    strings(c)?; // loop momenta
    strings(c)?; // external momenta
    strings(c)?; // parameters
    u32v(c)?; // dimension
    for _ in 0..len(c, 2)? {
        u32v(c)?; // constant
        u32s(c)?; // coefficients
    }
    for _ in 0..len(c, 1)? {
        u32s(c)?; // external Gram rows
    }
    u32s(c) // power shifts
}

/// Offsets of a maps record: (end of the copied prefix, state, atoms).
fn layout(src: &[u8]) -> Result<(usize, &[u8], &[u8])> {
    if !src.starts_with(MAPS_MAGIC) {
        return Err(Error::BadMagic {
            what: "RustRed compact terminal maps",
        });
    }
    let body = &src[MAPS_MAGIC.len()..];
    let mut c = Cursor::new(body, "compact terminal maps");
    for _ in 0..len(&mut c, 2)? {
        string(&mut c)?; // fingerprint
        family_record(&mut c)?;
    }
    for _ in 0..len(&mut c, 4)? {
        key(&mut c)?;
        for _ in 0..len(&mut c, 3)? {
            key(&mut c)?;
            u32v(&mut c)?;
        }
        u32s(&mut c)?;
    }
    for _ in 0..len(&mut c, 2)? {
        key(&mut c)?;
    }
    let prefix = MAPS_MAGIC.len() + c.pos();
    let n = len(&mut c, 1)?;
    let state = c.take(n)?;
    let n = len(&mut c, 1)?;
    let atoms = c.take(n)?;
    if c.remaining() != 0 {
        return Err(Error::TrailingBytes {
            what: "compact terminal maps",
            count: c.remaining(),
        });
    }
    Ok((prefix, state, atoms))
}

/// Convert one `RR-APPLY-MAPS-01` payload (uncompressed native bytes).
pub fn convert_maps(src: &[u8], stats: &mut Stats) -> Result<Vec<u8>> {
    let (prefix, state_src, atoms) = layout(src)?;
    let mut st = Vec::with_capacity(state_src.len());
    let summary = state::transcode_state_section(state_src, &mut st, stats)?;
    let mut tb = Vec::with_capacity(atoms.len());
    convert_coefficient_table(atoms, &state::context(&summary), &mut tb, stats)?;
    let mut out = Vec::with_capacity(src.len() + 32);
    out.extend_from_slice(&src[..prefix]);
    put_uvar(&mut out, st.len() as u64);
    out.extend_from_slice(&st);
    put_uvar(&mut out, tb.len() as u64);
    out.extend_from_slice(&tb);
    Ok(out)
}

/// The Symbolica pieces of a maps payload, for verification tools.
pub fn maps_parts(src: &[u8]) -> Result<Vec<Part<'_>>> {
    let (_, state, atoms) = layout(src)?;
    let mut parts = vec![Part::State(state)];
    table_parts(atoms, &mut parts)?;
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_str(out: &mut Vec<u8>, s: &str) {
        put_uvar(out, s.len() as u64);
        out.extend_from_slice(s.as_bytes());
    }

    /// A maps record around the state and atom records of a fixture
    /// exported by Symbolica 394f6e16d: the converted record must carry
    /// exactly the converted state and native table, with the prefix copied.
    #[test]
    fn maps_record_converts_its_state_and_table_only() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/stream_state_records.bin");
        let blob = std::fs::read(path).unwrap();
        let (used, summary) = state::transcode_state(&blob, &mut Vec::new(), &mut Stats::default()).unwrap();
        let ctx = state::context(&summary);
        let mut records = Vec::new();
        let mut at = used;
        while at < blob.len() {
            let n = state::transcode_record(&blob[at..], &ctx, &mut Vec::new(), &mut Stats::default()).unwrap();
            records.push(&blob[at..at + n]);
            at += n;
        }
        assert!(records.len() >= 2);
        let mut table = (records.len() as u64).to_le_bytes().to_vec();
        for r in &records {
            table.extend_from_slice(&(r.len() as u64).to_le_bytes());
            table.extend_from_slice(r);
        }
        let state_src = &blob[..used];
        let mut rec = Vec::new();
        rec.extend_from_slice(MAPS_MAGIC);
        put_uvar(&mut rec, 1);
        put_str(&mut rec, "fingerprint");
        put_str(&mut rec, "name");
        for _ in 0..3 {
            put_uvar(&mut rec, 1);
            put_str(&mut rec, "k1");
        }
        put_uvar(&mut rec, 4); // dimension
        put_uvar(&mut rec, 1); // one denominator
        put_uvar(&mut rec, 300);
        put_uvar(&mut rec, 1);
        put_uvar(&mut rec, 70000);
        put_uvar(&mut rec, 0); // external Gram
        put_uvar(&mut rec, 0); // power shifts
        put_uvar(&mut rec, 1); // one row
        put_uvar(&mut rec, 0);
        put_uvar(&mut rec, 2);
        put_uvar(&mut rec, 1);
        put_uvar(&mut rec, 3); // key {0, [-1, -2]}
        put_uvar(&mut rec, 1);
        put_uvar(&mut rec, 0);
        put_uvar(&mut rec, 0);
        put_uvar(&mut rec, 0); // one term {0, []} x 0
        put_uvar(&mut rec, 1);
        put_uvar(&mut rec, 1); // guards [1]
        put_uvar(&mut rec, 1);
        put_uvar(&mut rec, 0);
        put_uvar(&mut rec, 0); // remaining [{0, []}]
        let prefix = rec.len();
        put_uvar(&mut rec, state_src.len() as u64);
        rec.extend_from_slice(state_src);
        put_uvar(&mut rec, table.len() as u64);
        rec.extend_from_slice(&table);
        let mut stats = Stats::default();
        let out = convert_maps(&rec, &mut stats).unwrap();
        let mut st = Vec::new();
        let summary = state::transcode_state_section(state_src, &mut st, &mut Stats::default()).unwrap();
        let mut tb = Vec::new();
        convert_coefficient_table(&table, &state::context(&summary), &mut tb, &mut Stats::default()).unwrap();
        let mut expect = rec[..prefix].to_vec();
        put_uvar(&mut expect, st.len() as u64);
        expect.extend_from_slice(&st);
        put_uvar(&mut expect, tb.len() as u64);
        expect.extend_from_slice(&tb);
        assert_eq!(out, expect);
        assert_eq!(stats.states, 1);
        assert_eq!(maps_parts(&rec).unwrap().len(), 1 + records.len());
        // Truncation anywhere and a trailing byte are refused.
        for cut in [0, 15, 17, prefix - 1, prefix, prefix + 1, rec.len() - 1] {
            assert!(convert_maps(&rec[..cut], &mut Stats::default()).is_err(), "cut {cut}");
        }
        let mut long = rec.clone();
        long.push(0);
        assert!(convert_maps(&long, &mut Stats::default()).is_err());
    }

    #[test]
    fn varints_round_trip_in_shortest_form() {
        for (v, n) in [(0u64, 1usize), (250, 1), (251, 3), (65535, 3), (65536, 5), (u32::MAX as u64, 5), (1 << 40, 9)] {
            let mut out = Vec::new();
            put_uvar(&mut out, v);
            assert_eq!(out.len(), n, "{v}");
            assert_eq!(uvar(&mut Cursor::new(&out, "t"), u64::MAX).unwrap(), v);
        }
        assert!(uvar(&mut Cursor::new(&[254], "t"), u64::MAX).is_err());
        assert!(uvar(&mut Cursor::new(&[252, 0, 0, 0, 1], "t"), 1 << 20).is_err());
    }
}
