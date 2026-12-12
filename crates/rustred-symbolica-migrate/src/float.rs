//! Floating-point coefficient components: format-1 MPFR hexadecimal text to
//! format-6 canonical binary.
//!
//! Format 1 (Symbolica 394f6e16d with `float-mpfr`, as RustRed, GammaLoop and
//! vakint build it) stores a component as its binary precision (u32) and the
//! text of `rug::Float::to_string_radix(16, None)`, with zero written as `0`:
//! an optional `-`, hexadecimal digits with at most one `.`, an optional `@`
//! and a signed decimal exponent of 16; infinities `@inf@` / `-@inf@` and NaN
//! `@NaN@` / `-@NaN@`. MPFR prints enough digits for the value to read back
//! exactly, so the text is an exact dyadic rational `m * 2^k`.
//!
//! Format 6 stores a class byte (0 zero, 1 positive, 2 negative, 3 +inf,
//! 4 -inf, 5 NaN); finite nonzero values add the exponent `E` (zigzag LEB128,
//! i64) and the significand `M` (little-endian, top byte's high bit set, low
//! zero bytes removed) with value `M * 2^(E - 8 * len(M))`. For an odd `m`
//! with `n` bits, `E = k + n` and `M = m << (8 * ceil(n / 8) - n)`.
//!
//! The pure-Rust float backend of 394f6e16d (`float-astro`) wrote decimal
//! text instead; such payloads are not produced by any artifact this
//! converter targets and cannot be told apart from hexadecimal text, so they
//! are out of scope (see the specification).

use crate::error::{Error, Result};

/// An exactly decoded component value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Zero,
    PosInf,
    NegInf,
    NaN,
    /// `±M * 2^(exponent - 8 * significand.len())`, canonical as format 6 stores it.
    Finite {
        negative: bool,
        exponent: i64,
        significand: Vec<u8>,
        /// Significant bits of the odd integer mantissa.
        bits: u64,
    },
}

const ZERO: u8 = 0;
const POSITIVE: u8 = 1;
const NEGATIVE: u8 = 2;
const POS_INFINITY: u8 = 3;
const NEG_INFINITY: u8 = 4;
const NAN: u8 = 5;

fn err(what: impl Into<String>) -> Error {
    Error::Float { what: what.into() }
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Parse one MPFR hexadecimal text component exactly.
pub fn parse_mpfr_hex(text: &[u8]) -> Result<Value> {
    let shown = || String::from_utf8_lossy(&text[..text.len().min(64)]).into_owned();
    match text {
        b"0" | b"-0" => return Ok(Value::Zero),
        b"@inf@" => return Ok(Value::PosInf),
        b"-@inf@" => return Ok(Value::NegInf),
        b"@NaN@" | b"-@NaN@" => return Ok(Value::NaN),
        _ => {}
    }
    let (negative, body) = match text.split_first() {
        Some((b'-', rest)) => (true, rest),
        _ => (false, text),
    };
    let (digits, exponent) = match body.iter().position(|&c| c == b'@') {
        Some(at) => (&body[..at], Some(&body[at + 1..])),
        None => (body, None),
    };
    let mut nibbles: Vec<u8> = Vec::with_capacity(digits.len());
    let mut frac: Option<i128> = None;
    for &c in digits {
        if c == b'.' {
            if frac.is_some() {
                return Err(err(format!("two points in {:?}", shown())));
            }
            frac = Some(0);
            continue;
        }
        let d = hex(c).ok_or_else(|| err(format!("invalid digit in {:?}", shown())))?;
        nibbles.push(d);
        if let Some(f) = frac.as_mut() {
            *f += 1;
        }
    }
    if nibbles.is_empty() {
        return Err(err(format!("no digits in {:?}", shown())));
    }
    let exp16: i128 = match exponent {
        None => 0,
        Some(e) => {
            let (neg, num) = match e.split_first() {
                Some((b'-', r)) => (true, r),
                Some((b'+', r)) => (false, r),
                _ => (false, e),
            };
            if num.is_empty() || num.len() > 30 || !num.iter().all(u8::is_ascii_digit) {
                return Err(err(format!("invalid exponent in {:?}", shown())));
            }
            let v: i128 = std::str::from_utf8(num).unwrap().parse().unwrap();
            if neg { -v } else { v }
        }
    };
    // Strip zero nibbles at both ends; trailing ones raise the exponent.
    let first = nibbles.iter().position(|&d| d != 0);
    let Some(first) = first else {
        return Ok(Value::Zero);
    };
    let last = nibbles.iter().rposition(|&d| d != 0).unwrap();
    let dropped_low = (nibbles.len() - 1 - last) as i128;
    let nib = &nibbles[first..=last];
    // value = (sum nib[i] 16^(L-1-i)) * 2^k
    let k = 4 * (exp16 - frac.unwrap_or(0) + dropped_low);
    let lz = (nib[0].leading_zeros() - 4) as u64; // within a 4-bit field
    let tz = nib[nib.len() - 1].trailing_zeros() as u64;
    let n = 4 * nib.len() as u64 - lz - tz;
    let e = k + tz as i128 + n as i128;
    let exponent = i64::try_from(e).map_err(|_| err(format!("exponent out of range in {:?}", shown())))?;
    // Significant bits, most significant first, left-aligned to bytes.
    let nbytes = n.div_ceil(8) as usize;
    let mut be = vec![0u8; nbytes];
    let total = 4 * nib.len() as u64;
    for (bit, i) in (lz..total - tz).enumerate() {
        let d = nib[(i / 4) as usize];
        if (d >> (3 - (i % 4))) & 1 == 1 {
            be[bit / 8] |= 0x80 >> (bit % 8);
        }
    }
    be.reverse();
    Ok(Value::Finite {
        negative,
        exponent,
        significand: be,
        bits: n,
    })
}

/// Append the canonical binary payload (without precision).
pub fn write_binary(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Zero => out.push(ZERO),
        Value::PosInf => out.push(POS_INFINITY),
        Value::NegInf => out.push(NEG_INFINITY),
        Value::NaN => out.push(NAN),
        Value::Finite {
            negative,
            exponent,
            significand,
            ..
        } => {
            out.push(if *negative { NEGATIVE } else { POSITIVE });
            let mut z = ((*exponent as u64) << 1) ^ ((*exponent >> 63) as u64);
            loop {
                let byte = (z & 0x7f) as u8;
                z >>= 7;
                out.push(byte | if z == 0 { 0 } else { 0x80 });
                if z == 0 {
                    break;
                }
            }
            out.extend_from_slice(significand);
        }
    }
}

/// Check a decoded value against its precision as the format-6 reader does.
pub fn check_precision(v: &Value, precision: u32) -> Result<()> {
    if precision == 0 {
        return Err(err("precision 0"));
    }
    if let Value::Finite { bits, .. } = v
        && *bits > u64::from(precision)
    {
        return Err(err(format!(
            "{bits} significant bits exceed the precision {precision}"
        )));
    }
    Ok(())
}

/// Validate a format-6 binary payload (as `numerica`'s `parse`) and return
/// its significant bits; used by the self-check.
pub fn check_binary(data: &[u8]) -> std::result::Result<u64, &'static str> {
    let Some(&tag) = data.first() else {
        return Err("empty float payload");
    };
    if tag != POSITIVE && tag != NEGATIVE {
        return if matches!(tag, ZERO | POS_INFINITY | NEG_INFINITY | NAN) && data.len() == 1 {
            Ok(0)
        } else {
            Err("invalid float class or special-value payload length")
        };
    }
    let mut end = 1;
    for shift in (0..70).step_by(7) {
        let byte = *data.get(end).ok_or("truncated float exponent")?;
        end += 1;
        if shift == 63 && byte > 1 {
            return Err("float exponent exceeds i64 encoding");
        }
        if byte & 0x80 == 0 {
            if shift != 0 && byte == 0 {
                return Err("noncanonical float exponent");
            }
            break;
        }
    }
    let significand = &data[end..];
    if significand.first().is_none_or(|&b| b == 0) || significand.last().is_none_or(|b| b & 0x80 == 0) {
        return Err("missing or noncanonical float significand");
    }
    Ok(significand.len() as u64 * 8 - significand[0].trailing_zeros() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finite(text: &str) -> (bool, i64, Vec<u8>, u64) {
        match parse_mpfr_hex(text.as_bytes()).unwrap() {
            Value::Finite {
                negative,
                exponent,
                significand,
                bits,
            } => (negative, exponent, significand, bits),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn exact_values() {
        // 1 = 0.1b * 2^1: E = 1, M = 0x80.
        assert_eq!(finite("1"), (false, 1, vec![0x80], 1));
        // 1.5 = 1.8 hex
        assert_eq!(finite("1.8"), (false, 1, vec![0xc0], 2));
        // -0.75 = -c.0@-1 = -0.c
        assert_eq!(finite("-c.000@-1"), (true, 0, vec![0xc0], 2));
        // 256 = 1.00@2
        assert_eq!(finite("1.00@2"), (false, 9, vec![0x80], 1));
        // 0x1ff = 511: 9 bits, M = 511 << 7 over 2 bytes
        assert_eq!(finite("1ff"), (false, 9, (511u16 << 7).to_le_bytes().to_vec(), 9));
        assert_eq!(parse_mpfr_hex(b"0").unwrap(), Value::Zero);
        assert_eq!(parse_mpfr_hex(b"-@inf@").unwrap(), Value::NegInf);
        assert!(parse_mpfr_hex(b"1.2.3").is_err());
        assert!(parse_mpfr_hex(b"1@").is_err());
        assert!(parse_mpfr_hex(b"g").is_err());
        assert!(parse_mpfr_hex(b"").is_err());
    }

    #[test]
    fn binary_round_trip_checks() {
        for text in ["1", "1.8", "-c.000@-1", "1.00@2", "1ff", "3.243f6a8885a308d313198a2e037073@0"] {
            let v = parse_mpfr_hex(text.as_bytes()).unwrap();
            let mut out = Vec::new();
            write_binary(&v, &mut out);
            let bits = check_binary(&out).unwrap();
            let Value::Finite { bits: b, .. } = v else { panic!() };
            assert_eq!(bits, b, "{text}");
        }
    }
}
