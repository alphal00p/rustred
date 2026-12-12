//! Atom payloads: storage format 1 (Symbolica save format 6, fork 394f6e16d)
//! to storage format 6 (save format 11, community b79ed1e55).
//!
//! Node layout (both formats): one tag byte (type in bits 0-2, bit 7 "not
//! normalized", bits 3-6 symbol attributes or node flags), then
//! - Num: a packed coefficient;
//! - Var: packed `(symbol id, 2 * extra attributes + 1)`;
//! - Fun: packed `(byte length, 1)`, packed `((extra << 32) | id, argument
//!   count)`, the arguments; the byte length counts from the second pair;
//! - Mul / Add: packed `(argument count, byte length)`, the arguments;
//! - Pow: base, exponent.
//!
//! Format 6 differs only in:
//! 1. an exact real integer in -15..=15 is the single byte
//!    `((v + 16) << 3) | 1` (zero is `0x81`), never a packed coefficient;
//! 2. a Pow whose base is a Var and whose exponent is such an inline integer
//!    carries flag `0x08`; no other Pow flag exists;
//! 3. floats are `COMPACT_FLOAT` binary (see [`crate::float`]);
//! 4. container headers are recomputed with the narrowest widths (the
//!    payloads shrink);
//! 5. like Symbolica's own format-5 import, every Fun, Mul, Add and Pow is
//!    marked "not normalized", so the importer renormalizes after renaming.
//!
//! The conversion is a single pass with an explicit stack (no recursion), so
//! nesting depth is bounded by the input length only.

use crate::error::{Error, Result};
use crate::float;
use crate::packed::{self, *};

pub const NUM_ID: u8 = 1;
pub const VAR_ID: u8 = 2;
pub const FUN_ID: u8 = 3;
pub const MUL_ID: u8 = 4;
pub const ADD_ID: u8 = 5;
pub const POW_ID: u8 = 6;
pub const TYPE_MASK: u8 = 0b0000_0111;
pub const NOT_NORMALIZED: u8 = 0b1000_0000;
pub const SYMBOL_FLAGS: u8 = 0b0111_1000;
pub const MUL_HAS_COEFF_FLAG: u8 = 0b0100_0000;
pub const POW_HAS_SMALL_INT_FLAG: u8 = 0b0000_1000;

/// Atom storage format read (Symbolica save format 6).
pub const OLD_ATOM_FORMAT: u8 = 1;
/// Atom storage format written (Symbolica save format 11).
pub const NEW_ATOM_FORMAT: u8 = 6;

/// The single-byte header of an inline integer in -15..=15.
pub const fn inline_header(value: i64) -> u8 {
    (((value + 16) as u8) << 3) | NUM_ID
}

/// What the state that accompanies an atom declares; used to validate
/// rational-polynomial and finite-field references. `None` when the atom
/// travels without a state (then only their framing is checked).
#[derive(Clone, Debug, Default)]
pub struct Context {
    /// Number of variables of every variable list of the state, in order.
    pub var_lists: Option<Vec<u64>>,
    /// Number of finite fields of the state.
    pub finite_fields: Option<u64>,
    /// Symbol indices the state defines (sorted); variables and functions
    /// must use one of them. Symbolica b79ed1e55 panics on an index it
    /// cannot map, so this is checked here.
    pub symbols: Option<Vec<u32>>,
}

fn check_known_symbol(ctx: &Context, id: u64, at: usize) -> Result<()> {
    if let Some(ids) = &ctx.symbols
        && u32::try_from(id).map_or(true, |id| ids.binary_search(&id).is_err())
    {
        return Err(Error::malformed(
            format!("symbol {id} is not defined by the state"),
            at,
        ));
    }
    Ok(())
}

/// Conversion counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub states: u64,
    pub atoms: u64,
    pub nodes: u64,
    pub inline_integers: u64,
    pub pow_flags: u64,
    pub floats: u64,
    pub rat_polys: u64,
    /// Rational polynomials checked for framing only (no state available).
    pub rat_polys_unverified: u64,
    pub atom_bytes_in: u64,
    pub atom_bytes_out: u64,
}

impl Stats {
    pub fn add(&mut self, o: &Stats) {
        self.states += o.states;
        self.atoms += o.atoms;
        self.nodes += o.nodes;
        self.inline_integers += o.inline_integers;
        self.pow_flags += o.pow_flags;
        self.floats += o.floats;
        self.rat_polys += o.rat_polys;
        self.rat_polys_unverified += o.rat_polys_unverified;
        self.atom_bytes_in += o.atom_bytes_in;
        self.atom_bytes_out += o.atom_bytes_out;
    }
}

struct Frame {
    kind: u8,
    out_start: usize,
    header_end: usize,
    limit: usize,
    exact: bool,
    count: u64,
    remaining: u64,
}

/// Convert one format-1 atom payload (no frame header), appending the
/// format-6 payload to `out`. The input must be exactly one atom.
pub fn transcode_atom(data: &[u8], ctx: &Context, out: &mut Vec<u8>, stats: &mut Stats) -> Result<()> {
    let base = out.len();
    if data.is_empty() {
        return Err(Error::Truncated {
            what: "atom",
            offset: 0,
        });
    }
    let mut frames: Vec<Frame> = Vec::new();
    let mut pos = 0usize;
    let mut top_done = false;
    loop {
        while let Some(f) = frames.last() {
            if f.remaining != 0 {
                break;
            }
            let f = frames.pop().unwrap();
            if f.exact && pos != f.limit {
                return Err(Error::malformed(
                    "container byte length does not match its children",
                    pos,
                ));
            }
            finish(out, &f, stats);
        }
        let limit = match frames.last_mut() {
            Some(f) => {
                f.remaining -= 1;
                f.limit
            }
            None => {
                if top_done {
                    break;
                }
                top_done = true;
                data.len()
            }
        };
        let tag = *data.get(pos..limit).and_then(<[u8]>::first).ok_or(Error::Truncated {
            what: "atom node",
            offset: pos,
        })?;
        stats.nodes += 1;
        match tag & TYPE_MASK {
            NUM_ID => {
                if tag != NUM_ID {
                    return Err(Error::noncanonical("numeric node with flags", pos));
                }
                pos += 1 + transcode_number(&data[pos + 1..limit], pos + 1, ctx, out, stats)?;
            }
            VAR_ID => {
                if tag & NOT_NORMALIZED != 0 {
                    return Err(Error::noncanonical("variable node marked not normalized", pos));
                }
                let p = read_pair(&data[pos + 1..limit], pos + 1)?;
                check_symbol_pair(&data[pos + 1], &p, pos + 1, false)?;
                check_known_symbol(ctx, p.num, pos + 1)?;
                out.push(tag);
                write_pair(out, p.num, p.den, false);
                pos += 1 + p.len;
            }
            FUN_ID => {
                let at = pos + 1;
                if !matches!(data.get(at), Some(1..=4)) {
                    if at >= limit {
                        return Err(Error::Truncated {
                            what: "function header",
                            offset: at,
                        });
                    }
                    return Err(Error::malformed("invalid function size header", at));
                }
                let size = read_pair(&data[at..limit], at)?;
                let payload_start = at + size.len;
                let payload_end = checked_end(payload_start, size.num, limit, "function payload")?;
                let meta = read_pair(&data[payload_start..payload_end], payload_start)?;
                check_symbol_pair(&data[payload_start], &meta, payload_start, true)?;
                check_known_symbol(ctx, meta.num & 0xffff_ffff, payload_start)?;
                let out_start = out.len();
                out.push(tag | NOT_NORMALIZED);
                out.extend_from_slice(&[1, 0]);
                let header_end = out.len();
                write_pair(out, meta.num, meta.den, false);
                pos = payload_start + meta.len;
                frames.push(Frame {
                    kind: FUN_ID,
                    out_start,
                    header_end,
                    limit: payload_end,
                    exact: true,
                    count: meta.den,
                    remaining: meta.den,
                });
            }
            kind @ (MUL_ID | ADD_ID) => {
                let allowed = TYPE_MASK | NOT_NORMALIZED | if kind == MUL_ID { MUL_HAS_COEFF_FLAG } else { 0 };
                if tag & !allowed != 0 {
                    return Err(Error::noncanonical("unexpected product or sum flags", pos));
                }
                let at = pos + 1;
                let p = read_pair(&data[at..limit], at)?;
                if p.negative {
                    return Err(Error::malformed("signed list header", at));
                }
                let payload_start = at + p.len;
                let payload_end = checked_end(payload_start, p.den, limit, "list payload")?;
                if p.num > (payload_end - payload_start) as u64 {
                    return Err(Error::malformed("more arguments than payload bytes", at));
                }
                let out_start = out.len();
                out.push(tag | NOT_NORMALIZED);
                out.extend_from_slice(&[0x11, 0, 0]);
                let header_end = out.len();
                pos = payload_start;
                frames.push(Frame {
                    kind,
                    out_start,
                    header_end,
                    limit: payload_end,
                    exact: true,
                    count: p.num,
                    remaining: p.num,
                });
            }
            POW_ID => {
                if tag & !(TYPE_MASK | NOT_NORMALIZED) != 0 {
                    return Err(Error::noncanonical("unexpected power flags", pos));
                }
                let out_start = out.len();
                out.push(tag | NOT_NORMALIZED);
                pos += 1;
                frames.push(Frame {
                    kind: POW_ID,
                    out_start,
                    header_end: out.len(),
                    limit,
                    exact: false,
                    count: 2,
                    remaining: 2,
                });
            }
            _ => return Err(Error::UnknownAtomNode { tag, offset: pos }),
        }
    }
    if pos != data.len() {
        return Err(Error::TrailingBytes {
            what: "atom",
            count: data.len() - pos,
        });
    }
    stats.atoms += 1;
    stats.atom_bytes_in += data.len() as u64;
    stats.atom_bytes_out += (out.len() - base) as u64;
    check_format6(&out[base..]).map_err(|what| Error::SelfCheck { what })
}

fn checked_end(start: usize, len: u64, limit: usize, what: &'static str) -> Result<usize> {
    usize::try_from(len)
        .ok()
        .and_then(|l| start.checked_add(l))
        .filter(|&e| e <= limit)
        .ok_or(Error::Truncated { what, offset: start })
}

/// Var and Fun symbol pairs: no sign; the symbol id fits u32.
fn check_symbol_pair(header: &u8, p: &Pair, at: usize, function: bool) -> Result<()> {
    if header & SIGN != 0 {
        return Err(Error::malformed("signed symbol metadata", at));
    }
    let id = if function { p.num & 0xffff_ffff } else { p.num };
    if id > u32::MAX as u64 || (!function && p.den > u32::MAX as u64 * 2 + 1) {
        return Err(Error::malformed("symbol metadata out of range", at));
    }
    Ok(())
}

fn finish(out: &mut Vec<u8>, f: &Frame, stats: &mut Stats) {
    match f.kind {
        POW_ID => {
            let base = f.out_start + 1;
            if out[base] & TYPE_MASK == VAR_ID {
                // Written by this converter: a valid narrow pair.
                let var = read_pair(&out[base + 1..], 0).expect("converted variable");
                let exp = &out[base + 1 + var.len..];
                if exp.len() == 1 && exp[0] & TYPE_MASK == NUM_ID && exp[0] != NUM_ID {
                    out[f.out_start] |= POW_HAS_SMALL_INT_FLAG;
                    stats.pow_flags += 1;
                }
            }
        }
        _ => {
            let size = (out.len() - f.header_end) as u64;
            let (header, len) = if f.kind == FUN_ID {
                packed::encode_pair(size, 1)
            } else {
                packed::encode_pair(f.count, size)
            };
            let range = f.out_start + 1..f.header_end;
            if range.len() == len {
                out[range].copy_from_slice(&header[..len]);
            } else {
                out.splice(range, header[..len].iter().copied());
            }
        }
    }
}

/// A rational in packed form: a narrow natural or an arbitrary-precision one.
enum Rational<'a> {
    Natural { negative: bool, magnitude: u64, den: u64 },
    Large(&'a [u8]),
}

impl Rational<'_> {
    fn is_zero(&self) -> bool {
        matches!(self, Rational::Natural { magnitude: 0, .. })
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Rational::Natural {
                negative,
                magnitude,
                den,
            } => write_pair(out, *magnitude, *den, *negative),
            Rational::Large(bytes) => out.extend_from_slice(bytes),
        }
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn read_rational(src: &[u8], base: usize, require_large: bool) -> Result<(Rational<'_>, usize)> {
    let Some(&tag) = src.first() else {
        return Err(Error::Truncated {
            what: "rational",
            offset: base,
        });
    };
    if tag & NUM_MASK == ARB_NUM {
        if tag != ARB_NUM | ARB_DEN {
            return Err(Error::malformed("invalid large rational header", base));
        }
        let p = read_pair(&src[1..], base + 1)?;
        // A zero numerator has no digits (directed infinities write their
        // zero component this way); a denominator always has some.
        if p.den == 0 {
            return Err(Error::malformed("large rational without denominator digits", base + 1));
        }
        let total = (1 + p.len as u64)
            .checked_add(p.num)
            .and_then(|t| t.checked_add(p.den))
            .and_then(|t| usize::try_from(t).ok())
            .filter(|&t| t <= src.len())
            .ok_or(Error::Truncated {
                what: "large rational",
                offset: base,
            })?;
        return Ok((Rational::Large(&src[..total]), total));
    }
    if require_large {
        return Err(Error::malformed("infinity direction is not a large rational", base));
    }
    if !(1..=4).contains(&(tag & NUM_MASK)) {
        return Err(Error::UnknownCoefficient { tag, offset: base });
    }
    let p = read_pair(src, base)?;
    let limit = if p.negative { 1u64 << 63 } else { i64::MAX as u64 };
    if p.num > limit || p.den == 0 || p.den > i64::MAX as u64 {
        return Err(Error::malformed("rational outside the i64 range", base));
    }
    if (p.num == 0 && (p.den != 1 || p.negative)) || (p.num != 0 && gcd(p.num, p.den) != 1) {
        return Err(Error::noncanonical("rational not in lowest terms", base));
    }
    Ok((
        Rational::Natural {
            negative: p.negative,
            magnitude: p.num,
            den: p.den,
        },
        p.len,
    ))
}

/// Convert the coefficient at `src` (after a Num tag), appending the whole
/// format-6 Num node. Returns the bytes consumed from `src`.
fn transcode_number(src: &[u8], base: usize, ctx: &Context, out: &mut Vec<u8>, stats: &mut Stats) -> Result<usize> {
    let Some(&tag) = src.first() else {
        return Err(Error::Truncated {
            what: "coefficient",
            offset: base,
        });
    };
    match tag {
        RAT_POLY => {
            let len = src.get(1..5).ok_or(Error::Truncated {
                what: "rational polynomial",
                offset: base,
            })?;
            let len = u32::from_le_bytes(len.try_into().unwrap()) as usize;
            let payload = src.get(5..5 + len).ok_or(Error::Truncated {
                what: "rational polynomial",
                offset: base + 5,
            })?;
            check_rat_poly(payload, base + 5, ctx, stats)?;
            stats.rat_polys += 1;
            out.push(NUM_ID);
            out.extend_from_slice(&src[..5 + len]);
            Ok(5 + len)
        }
        FLOAT => {
            let consumed = transcode_float(src, base, out)?;
            stats.floats += 1;
            Ok(consumed)
        }
        COMPLEX => {
            let (re, a) = read_rational(&src[1..], base + 1, false)?;
            let (im, b) = read_rational(&src[1 + a..], base + 1 + a, false)?;
            if im.is_zero() {
                return Err(Error::noncanonical("complex number with zero imaginary part", base));
            }
            out.push(NUM_ID);
            out.push(COMPLEX);
            re.write(out);
            im.write(out);
            Ok(1 + a + b)
        }
        INDETERMINATE | COMPLEX_INFINITY => {
            out.push(NUM_ID);
            out.push(tag);
            Ok(1)
        }
        DIRECTED_INFINITY => {
            let (_, a) = read_rational(&src[1..], base + 1, true)?;
            let (_, b) = read_rational(&src[1 + a..], base + 1 + a, true)?;
            out.push(NUM_ID);
            out.extend_from_slice(&src[..1 + a + b]);
            Ok(1 + a + b)
        }
        FIN_NUM => {
            let p = read_pair(&src[1..], base + 1)?;
            if p.negative {
                return Err(Error::malformed("signed finite-field element", base + 1));
            }
            if let Some(n) = ctx.finite_fields
                && p.den >= n
            {
                return Err(Error::malformed("finite-field index outside the state", base + 1));
            }
            out.push(NUM_ID);
            out.push(FIN_NUM);
            write_pair(out, p.num, p.den, false);
            Ok(1 + p.len)
        }
        _ => {
            let (r, n) = read_rational(src, base, false)?;
            match r {
                Rational::Natural {
                    negative,
                    magnitude,
                    den: 1,
                } if magnitude <= 15 => {
                    let v = magnitude as i64;
                    out.push(inline_header(if negative { -v } else { v }));
                    stats.inline_integers += 1;
                }
                _ => {
                    out.push(NUM_ID);
                    r.write(out);
                }
            }
            Ok(n)
        }
    }
}

/// Old FLOAT: tag, then per component u64 length, u32 precision, MPFR text.
fn transcode_float(src: &[u8], base: usize, out: &mut Vec<u8>) -> Result<usize> {
    let mut at = 1usize;
    let mut parts: Vec<(u32, float::Value)> = Vec::with_capacity(2);
    for _ in 0..2 {
        let len = src.get(at..at + 8).ok_or(Error::Truncated {
            what: "float component",
            offset: base + at,
        })?;
        let len = u64::from_le_bytes(len.try_into().unwrap());
        let len = usize::try_from(len)
            .ok()
            .filter(|&l| l >= 5 && at + 8 + l <= src.len())
            .ok_or(Error::Truncated {
                what: "float component",
                offset: base + at,
            })?;
        let comp = &src[at + 8..at + 8 + len];
        let precision = u32::from_le_bytes(comp[..4].try_into().unwrap());
        let value = float::parse_mpfr_hex(&comp[4..])?;
        float::check_precision(&value, precision)?;
        parts.push((precision, value));
        at += 8 + len;
    }
    let (re_prec, re) = &parts[0];
    let (im_prec, im) = &parts[1];
    let mut re_bytes = re_prec.to_le_bytes().to_vec();
    float::write_binary(re, &mut re_bytes);
    let mut im_bytes = Vec::new();
    if *im == float::Value::Zero {
        if im_prec != re_prec {
            im_bytes.extend_from_slice(&im_prec.to_le_bytes());
        }
    } else {
        im_bytes.extend_from_slice(&im_prec.to_le_bytes());
        float::write_binary(im, &mut im_bytes);
    }
    out.push(NUM_ID);
    out.push(COMPACT_FLOAT);
    write_pair(out, re_bytes.len() as u64, im_bytes.len() as u64, false);
    out.extend_from_slice(&re_bytes);
    out.extend_from_slice(&im_bytes);
    Ok(at)
}

/// Rational-polynomial payload (unchanged between the formats):
/// packed `(variable list, numerator terms)`, packed `(denominator terms, 1)`,
/// u16 exponents (terms x variables), then one integer per term
/// (1: i64, 2: i128, 4 / 5: packed `(byte count, 1)` and that many
/// little-endian magnitude bytes, positive / negative).
fn check_rat_poly(p: &[u8], base: usize, ctx: &Context, stats: &mut Stats) -> Result<()> {
    let a = read_pair(p, base)?;
    let b = read_pair(&p[a.len..], base + a.len)?;
    if a.negative || b.negative || b.den != 1 {
        return Err(Error::malformed("invalid rational polynomial header", base));
    }
    if b.num == 0 {
        return Err(Error::malformed("rational polynomial without denominator terms", base));
    }
    let Some(lists) = &ctx.var_lists else {
        stats.rat_polys_unverified += 1;
        return Ok(());
    };
    let nvars = usize::try_from(a.num)
        .ok()
        .and_then(|i| lists.get(i))
        .ok_or_else(|| Error::malformed("variable list index outside the state", base))?;
    // `a.den` counts the numerator terms, `b.num` the denominator terms.
    let terms = a
        .den
        .checked_add(b.num)
        .and_then(|t| usize::try_from(t).ok())
        .ok_or_else(|| Error::malformed("rational polynomial term count overflow", base))?;
    let mut at = a.len + b.len;
    let exps = (terms as u64)
        .checked_mul(*nvars)
        .and_then(|t| t.checked_mul(2))
        .and_then(|t| usize::try_from(t).ok())
        .filter(|&t| at + t <= p.len())
        .ok_or(Error::Truncated {
            what: "rational polynomial exponents",
            offset: base + at,
        })?;
    at += exps;
    for _ in 0..terms {
        let tag = *p.get(at).ok_or(Error::Truncated {
            what: "rational polynomial coefficient",
            offset: base + at,
        })?;
        at += 1;
        let size = match tag {
            1 => 8,
            2 => 16,
            4 | 5 => {
                let d = read_pair(&p[at..], base + at)?;
                if d.negative || d.den != 1 || d.num == 0 {
                    return Err(Error::malformed("invalid large polynomial coefficient", base + at));
                }
                at += d.len;
                usize::try_from(d.num).unwrap_or(usize::MAX)
            }
            _ => return Err(Error::malformed("invalid polynomial coefficient tag", base + at - 1)),
        };
        if size > p.len() - at {
            return Err(Error::Truncated {
                what: "rational polynomial coefficient",
                offset: base + at,
            });
        }
        at += size;
    }
    if at != p.len() {
        return Err(Error::TrailingBytes {
            what: "rational polynomial",
            count: p.len() - at,
        });
    }
    Ok(())
}

/// Mirror of Symbolica b79ed1e55's import validation for atom format 6
/// (`validate_atom_data_format`), plus the binary-float checks, applied to
/// every converted atom.
pub fn check_format6(data: &[u8]) -> std::result::Result<(), String> {
    struct F {
        end: usize,
        remaining: u64,
        exact: bool,
    }
    let var_payload = |d: &[u8]| -> std::result::Result<usize, String> {
        let p = read_pair(d, 0).map_err(|e| e.to_string())?;
        if d[0] & SIGN != 0 {
            return Err("signed variable metadata".into());
        }
        Ok(p.len)
    };
    let mut frames = vec![F {
        end: data.len(),
        remaining: 1,
        exact: true,
    }];
    let mut pos = 0usize;
    while let Some(f) = frames.last_mut() {
        if f.remaining == 0 {
            if f.exact && pos != f.end {
                return Err(format!("payload length mismatch at {pos}"));
            }
            frames.pop();
            continue;
        }
        f.remaining -= 1;
        let end = f.end;
        let tag = *data.get(pos..end).and_then(<[u8]>::first).ok_or("truncated node")?;
        let rest = &data[pos + 1..end];
        pos += 1;
        match tag & TYPE_MASK {
            NUM_ID => {
                if tag != NUM_ID {
                    continue;
                }
                let used = check_coefficient6(rest)?;
                pos += used;
            }
            VAR_ID => pos += var_payload(rest)?,
            POW_ID => {
                if tag & !(TYPE_MASK | NOT_NORMALIZED | POW_HAS_SMALL_INT_FLAG) != 0 {
                    return Err("noncanonical power flags".into());
                }
                let var_len = if rest.first().is_some_and(|b| b & TYPE_MASK == VAR_ID) {
                    Some(var_payload(&rest[1..])?)
                } else {
                    None
                };
                let inline_exp = var_len.is_some_and(|l| {
                    rest.get(1 + l).is_some_and(|&h| h & TYPE_MASK == NUM_ID && h != NUM_ID)
                });
                if tag & POW_HAS_SMALL_INT_FLAG != 0 {
                    if !inline_exp {
                        return Err("compact power flag without variable and inline integer".into());
                    }
                    pos += 1 + var_len.unwrap() + 1;
                } else {
                    if inline_exp {
                        return Err("variable power missing its compact flag".into());
                    }
                    frames.push(F {
                        end,
                        remaining: 2,
                        exact: false,
                    });
                }
            }
            t @ (FUN_ID | MUL_ID | ADD_ID) => {
                if t == FUN_ID && !matches!(rest.first(), Some(1..=4)) {
                    return Err("invalid function size header".into());
                }
                let p = read_pair(rest, 0).map_err(|e| e.to_string())?;
                pos += p.len;
                let (size, mut count) = if t == FUN_ID {
                    if p.den != 1 {
                        return Err("invalid function size header".into());
                    }
                    (p.num, 0)
                } else {
                    (p.den, p.num)
                };
                let payload_end = usize::try_from(size)
                    .ok()
                    .and_then(|s| pos.checked_add(s))
                    .filter(|&e| e <= end)
                    .ok_or("truncated container")?;
                if t == FUN_ID {
                    let m = read_pair(&data[pos..payload_end], 0).map_err(|e| e.to_string())?;
                    count = m.den;
                    pos += m.len;
                }
                frames.push(F {
                    end: payload_end,
                    remaining: count,
                    exact: true,
                });
            }
            _ => return Err("unknown node type".into()),
        }
    }
    Ok(())
}

/// Format-6 coefficient check (Symbolica's `validate_packed_coefficient`,
/// the inline-integer rule and the binary-float payload rules).
fn check_coefficient6(d: &[u8]) -> std::result::Result<usize, String> {
    let tag = *d.first().ok_or("missing coefficient")?;
    let rational = |s: &[u8], large: bool| -> std::result::Result<usize, String> {
        let t = *s.first().ok_or("missing rational")?;
        if t & NUM_MASK == ARB_NUM {
            let p = read_pair(&s[1..], 0).map_err(|e| e.to_string())?;
            let total = 1 + p.len + (p.num + p.den) as usize;
            if total > s.len() {
                return Err("truncated large rational".into());
            }
            Ok(total)
        } else if large {
            Err("invalid infinity direction".into())
        } else {
            Ok(read_pair(s, 0).map_err(|e| e.to_string())?.len)
        }
    };
    match tag {
        COMPACT_FLOAT => {
            let h = read_pair(&d[1..], 0).map_err(|e| e.to_string())?;
            if d[1] & SIGN != 0 || h.len != pair_size(h.num, h.den) {
                return Err("noncanonical float length header".into());
            }
            let re_len = h.num as usize;
            // An omitted denominator reads as an imaginary length of 1, which
            // the component checks below refuse, as Symbolica's reader does.
            let im_len = h.den as usize;
            let start = 1 + h.len;
            let re = d.get(start..start + re_len).ok_or("truncated float")?;
            let im = d.get(start + re_len..start + re_len + im_len).ok_or("truncated float")?;
            if re.len() < 5 {
                return Err("short real float component".into());
            }
            let bits = float::check_binary(&re[4..]).map_err(str::to_owned)?;
            if bits > u32::from_le_bytes(re[..4].try_into().unwrap()) as u64 {
                return Err("float significand exceeds its precision".into());
            }
            if !im.is_empty() {
                if im.len() < 4 || (im.len() == 4 && im == &re[..4]) {
                    return Err("noncanonical imaginary float component".into());
                }
                if im.len() > 4 {
                    let bits = float::check_binary(&im[4..]).map_err(str::to_owned)?;
                    if im[4..] == [0] || bits > u32::from_le_bytes(im[..4].try_into().unwrap()) as u64 {
                        return Err("noncanonical imaginary float component".into());
                    }
                }
            }
            Ok(start + re_len + im_len)
        }
        FLOAT => Err("fixed-length float in format 6".into()),
        COMPLEX | DIRECTED_INFINITY => {
            let a = rational(&d[1..], tag == DIRECTED_INFINITY)?;
            let b = rational(&d[1 + a..], tag == DIRECTED_INFINITY)?;
            Ok(1 + a + b)
        }
        INDETERMINATE | COMPLEX_INFINITY => Ok(1),
        RAT_POLY => {
            let len = u32::from_le_bytes(d.get(1..5).ok_or("truncated polynomial")?.try_into().unwrap()) as usize;
            if 5 + len > d.len() {
                return Err("truncated polynomial".into());
            }
            Ok(5 + len)
        }
        _ if tag & NUM_MASK == FIN_NUM => Ok(1 + read_pair(&d[1..], 0).map_err(|e| e.to_string())?.len),
        _ => {
            let n = rational(d, false)?;
            if tag & NUM_MASK != ARB_NUM {
                let p = read_pair(d, 0).map_err(|e| e.to_string())?;
                if p.den == 1 && p.num <= 15 {
                    return Err("small integer must use its inline header".into());
                }
            }
            Ok(n)
        }
    }
}
