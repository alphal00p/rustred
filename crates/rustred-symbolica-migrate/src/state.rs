//! Symbolica state exports: version 6 to version 11.
//!
//! The state layout is the same in both versions apart from the embedded
//! atom records (`u8 atom format, u64 byte length, payload`):
//!
//! - u32 magic `0x37871367`, u16 version, u8 flag (`1` full, else partial);
//! - u64 symbol count, then per symbol (partial exports first write its u32
//!   index): u32 + name, u32 + namespace, u8 attribute flags, u32 extra
//!   flags, u16 tag count and u32-prefixed tags, u16 alias count and
//!   u32-prefixed aliases, user data, u8 "exportable";
//! - user data: tag 0 none, 1 i64, 2 u32 + UTF-8, 3 atom record, 4 u32
//!   count and items, 5 u32 count and (key, value) pairs (key tag 1 i64,
//!   2 string, 3 atom record), 6 u32 + opaque bytes;
//! - u64 finite-field count and one u64 prime each;
//! - u64 variable-list count; per list a u64 variable count and per variable
//!   a u8 kind: 0 u32 symbol, 1 u64 temporary, 2 u32 symbol + atom record,
//!   3 atom record.
//!
//! The conversion copies every byte except the version (6 -> 11) and the
//! atom records, which are converted with [`crate::atom`]. A first pass
//! frames the state (skipping atom records by their lengths) and collects
//! the variable lists and finite fields, so atoms in user data, which precede
//! the lists, are validated against the complete state. Every symbol index
//! used by an atom or a variable list must be one the state defines (an
//! exporter always writes them; Symbolica b79ed1e55 panics on one it cannot
//! map).

use crate::atom::{self, Context, NEW_ATOM_FORMAT, OLD_ATOM_FORMAT, Stats};
use crate::cursor::Cursor;
use crate::error::{Error, Result};

pub const STATE_MAGIC: u32 = 0x3787_1367;
pub const OLD_STATE_VERSION: u16 = 6;
pub const NEW_STATE_VERSION: u16 = 11;
const MAX_USER_DATA_DEPTH: usize = 4096;

/// What a state declares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StateSummary {
    pub full: bool,
    pub symbols: u64,
    /// The symbol indices the state defines (sorted): atoms and variable
    /// lists may refer to these only.
    pub symbol_ids: Vec<u32>,
    pub finite_fields: u64,
    pub var_lists: Vec<u64>,
    /// Embedded atom records.
    pub atoms: usize,
}

struct Scan {
    summary: StateSummary,
    /// `(start, end)` of every atom record, in order.
    records: Vec<(usize, usize)>,
    end: usize,
}

/// Deterministic Miller-Rabin for u64 (these bases decide every n < 2^64).
pub fn is_odd_prime(n: u64) -> bool {
    if n < 3 || n.is_multiple_of(2) {
        return false;
    }
    let mul = |a: u64, b: u64| (a as u128 * b as u128 % n as u128) as u64;
    let pow = |mut b: u64, mut e: u64| {
        let mut r = 1u64;
        while e > 0 {
            if e & 1 == 1 {
                r = mul(r, b);
            }
            b = mul(b, b);
            e >>= 1;
        }
        r
    };
    let s = (n - 1).trailing_zeros();
    let d = (n - 1) >> s;
    'bases: for a in [2u64, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37] {
        if a % n == 0 {
            continue;
        }
        let mut x = pow(a, d);
        if x == 1 || x == n - 1 {
            continue;
        }
        for _ in 1..s {
            x = mul(x, x);
            if x == n - 1 {
                continue 'bases;
            }
        }
        return false;
    }
    true
}

fn string(c: &mut Cursor<'_>, what: &'static str) -> Result<()> {
    let n = c.u32()? as usize;
    let at = c.pos();
    let bytes = c.take(n)?;
    if std::str::from_utf8(bytes).is_err() {
        return Err(Error::malformed(format!("{what} is not UTF-8"), at));
    }
    Ok(())
}

fn record(c: &mut Cursor<'_>, records: &mut Vec<(usize, usize)>) -> Result<()> {
    let start = c.pos();
    let format = c.u8()?;
    if format != OLD_ATOM_FORMAT {
        return Err(Error::UnsupportedAtomFormat { found: format });
    }
    let data = c.take_u64_len()?;
    if data.is_empty() {
        return Err(Error::malformed("empty atom record", start));
    }
    records.push((start, c.pos()));
    Ok(())
}

fn user_data(c: &mut Cursor<'_>, records: &mut Vec<(usize, usize)>, depth: usize) -> Result<()> {
    if depth > MAX_USER_DATA_DEPTH {
        return Err(Error::TooDeep { what: "symbol user data" });
    }
    let at = c.pos();
    match c.u8()? {
        0 => {}
        1 => {
            c.take(8)?;
        }
        2 => string(c, "user data string")?,
        3 => record(c, records)?,
        4 => {
            let n = c.u32()? as u64;
            for _ in 0..c.count(n, 1)? {
                user_data(c, records, depth + 1)?;
            }
        }
        5 => {
            let n = c.u32()? as u64;
            for _ in 0..c.count(n, 2)? {
                let kat = c.pos();
                match c.u8()? {
                    1 => {
                        c.take(8)?;
                    }
                    2 => string(c, "user data key")?,
                    3 => record(c, records)?,
                    _ => return Err(Error::malformed("invalid user data key tag", kat)),
                }
                user_data(c, records, depth + 1)?;
            }
        }
        6 => {
            let n = c.u32()? as usize;
            c.take(n)?;
        }
        _ => return Err(Error::malformed("invalid user data tag", at)),
    }
    Ok(())
}

fn scan(src: &[u8]) -> Result<Scan> {
    let mut c = Cursor::new(src, "Symbolica state");
    if src.len() < 4 || c.u32()? != STATE_MAGIC {
        return Err(Error::BadMagic {
            what: "Symbolica state export",
        });
    }
    let version = c.u16()?;
    if version != OLD_STATE_VERSION {
        return Err(Error::UnsupportedStateVersion { found: version });
    }
    let full = c.u8()? == 1;
    let mut records = Vec::new();
    let symbols = c.u64()?;
    // name, namespace, flags, extra, tags, aliases, user data, exportable
    let min = 4 + 4 + 1 + 4 + 2 + 2 + 1 + 1 + if full { 0 } else { 4 };
    let n_symbols = c.count(symbols, min)?;
    if full && n_symbols > u32::MAX as usize {
        return Err(Error::malformed("too many symbols", 7));
    }
    let mut symbol_ids = Vec::with_capacity(n_symbols);
    for i in 0..n_symbols {
        symbol_ids.push(if full { i as u32 } else { c.u32()? });
        string(&mut c, "symbol name")?;
        string(&mut c, "symbol namespace")?;
        c.u8()?;
        c.u32()?;
        for _ in 0..c.u16()? {
            string(&mut c, "symbol tag")?;
        }
        for _ in 0..c.u16()? {
            string(&mut c, "symbol alias")?;
        }
        user_data(&mut c, &mut records, 0)?;
        let at = c.pos();
        if c.u8()? > 1 {
            return Err(Error::malformed("invalid exportable flag", at));
        }
    }
    // Exporters write ascending indices; a repeated index would make the
    // importer's map ambiguous.
    let mut sorted = symbol_ids.clone();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.len() != symbol_ids.len() {
        return Err(Error::malformed("repeated symbol index in the state", 7));
    }
    let symbol_ids = sorted;
    let known = |c: &mut Cursor<'_>| -> Result<()> {
        let at = c.pos();
        let id = c.u32()?;
        if symbol_ids.binary_search(&id).is_err() {
            return Err(Error::malformed(
                format!("variable list refers to symbol {id}, which the state does not define"),
                at,
            ));
        }
        Ok(())
    };
    let finite_fields = c.u64()?;
    for _ in 0..c.count(finite_fields, 8)? {
        let at = c.pos();
        let p = c.u64()?;
        if !is_odd_prime(p) {
            // Symbolica's Zp64 takes odd primes only (b79ed1e55 panics on 2).
            return Err(Error::malformed(format!("finite-field modulus {p} is not an odd prime"), at));
        }
    }
    let lists = c.u64()?;
    let mut var_lists = Vec::new();
    for _ in 0..c.count(lists, 8)? {
        let n = c.u64()?;
        for _ in 0..c.count(n, 5)? {
            let at = c.pos();
            match c.u8()? {
                0 => known(&mut c)?,
                1 => {
                    c.u64()?;
                }
                2 => {
                    known(&mut c)?;
                    record(&mut c, &mut records)?;
                }
                3 => record(&mut c, &mut records)?,
                _ => return Err(Error::malformed("invalid variable type", at)),
            }
        }
        var_lists.push(n);
    }
    Ok(Scan {
        summary: StateSummary {
            full,
            symbols,
            symbol_ids,
            finite_fields,
            var_lists,
            atoms: records.len(),
        },
        records,
        end: c.pos(),
    })
}

/// The context a state gives to the atoms that follow it.
pub fn context(summary: &StateSummary) -> Context {
    Context {
        var_lists: Some(summary.var_lists.clone()),
        finite_fields: Some(summary.finite_fields),
        symbols: Some(summary.symbol_ids.clone()),
    }
}

/// Convert one atom record (`u8 format 1, u64 length, payload`), appending a
/// format-6 record. Returns the bytes consumed.
pub fn transcode_record(src: &[u8], ctx: &Context, out: &mut Vec<u8>, stats: &mut Stats) -> Result<usize> {
    let mut c = Cursor::new(src, "atom record");
    let format = c.u8()?;
    if format != OLD_ATOM_FORMAT {
        return Err(Error::UnsupportedAtomFormat { found: format });
    }
    let data = c.take_u64_len()?;
    out.push(NEW_ATOM_FORMAT);
    let len_at = out.len();
    out.extend_from_slice(&[0; 8]);
    atom::transcode_atom(data, ctx, out, stats)?;
    let len = (out.len() - len_at - 8) as u64;
    out[len_at..len_at + 8].copy_from_slice(&len.to_le_bytes());
    Ok(c.pos())
}

/// Convert the state export at the start of `src`, appending the version-11
/// export to `out`. Returns the bytes consumed and the state's summary.
pub fn transcode_state(src: &[u8], out: &mut Vec<u8>, stats: &mut Stats) -> Result<(usize, StateSummary)> {
    let s = scan(src)?;
    let ctx = context(&s.summary);
    out.extend_from_slice(&src[..4]);
    out.extend_from_slice(&NEW_STATE_VERSION.to_le_bytes());
    let mut copied = 6;
    for &(start, end) in &s.records {
        out.extend_from_slice(&src[copied..start]);
        let used = transcode_record(&src[start..end], &ctx, out, stats)
            .map_err(|e| e.in_file(format!("state atom record at byte {start}")))?;
        debug_assert_eq!(used, end - start);
        copied = end;
    }
    out.extend_from_slice(&src[copied..s.end]);
    stats.states += 1;
    Ok((s.end, s.summary))
}

/// Convert a whole state section (nothing may follow the state).
pub fn transcode_state_section(src: &[u8], out: &mut Vec<u8>, stats: &mut Stats) -> Result<StateSummary> {
    let (used, summary) = transcode_state(src, out, stats)?;
    if used != src.len() {
        return Err(Error::TrailingBytes {
            what: "Symbolica state",
            count: src.len() - used,
        });
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::is_odd_prime;

    #[test]
    fn odd_primes() {
        let small: Vec<u64> = (0..60).filter(|&n| is_odd_prime(n)).collect();
        assert_eq!(small, [3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59]);
        for p in [2305843009213693951u64, 18446744073709551557, 4611686018427387847] {
            assert!(is_odd_prime(p), "{p}");
        }
        // Strong pseudoprimes to several bases, Carmichael numbers, squares.
        for n in [3215031751u64, 3825123056546413051, 561, 1105, 4294967297, 18446744073709551615, 9223372036854775807, 49] {
            assert!(!is_odd_prime(n), "{n}");
        }
    }
}
