//! Symbolica's packed integer pairs, identical in atom formats 1 and 6.
//!
//! One header byte: bits 0-3 numerator width (1 = u8, 2 = u16, 3 = u32,
//! 4 = u64), bits 4-6 denominator width (0 = omitted and equal to 1,
//! 1..=4 as for the numerator), bit 7 the numerator's sign. The values
//! follow little-endian. Symbolica writes the narrowest widths; so does
//! [`write_pair`].

use crate::error::{Error, Result};

pub const U8_NUM: u8 = 0b0000_0001;
pub const U16_NUM: u8 = 0b0000_0010;
pub const U32_NUM: u8 = 0b0000_0011;
pub const U64_NUM: u8 = 0b0000_0100;
pub const FIN_NUM: u8 = 0b0000_0101;
pub const ARB_NUM: u8 = 0b0000_0111;
pub const RAT_POLY: u8 = 0b0000_1000;
pub const FLOAT: u8 = 0b0000_1001;
pub const COMPLEX: u8 = 0b0000_1010;
pub const COMPACT_FLOAT: u8 = 0b0000_1011;
pub const INDETERMINATE: u8 = 0b0000_1100;
pub const COMPLEX_INFINITY: u8 = 0b0000_1101;
pub const DIRECTED_INFINITY: u8 = 0b0000_1111;
pub const U8_DEN: u8 = 0b0001_0000;
pub const ARB_DEN: u8 = 0b0111_0000;
pub const NUM_MASK: u8 = 0b0000_1111;
pub const DEN_MASK: u8 = 0b0111_0000;
pub const SIGN: u8 = 0b1000_0000;

/// A decoded packed pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pair {
    pub num: u64,
    /// 1 when the header omits the denominator.
    pub den: u64,
    pub negative: bool,
    /// Bytes the pair occupies, header included.
    pub len: usize,
}

/// Read a pair as Symbolica's checked import reader does (widths 1..=4 and
/// 0..=4, every byte present). `base` is the offset of `data` for errors.
pub fn read_pair(data: &[u8], base: usize) -> Result<Pair> {
    let Some(&tag) = data.first() else {
        return Err(Error::Truncated {
            what: "packed integer",
            offset: base,
        });
    };
    let num_width = tag & NUM_MASK;
    let den_width = (tag & DEN_MASK) >> 4;
    if !(1..=4).contains(&num_width) || den_width > 4 {
        return Err(Error::malformed("invalid packed integer widths", base));
    }
    let mut at = 1usize;
    let mut read = |width: u8| -> Result<u64> {
        if width == 0 {
            return Ok(1);
        }
        let size = 1usize << (width - 1);
        let bytes = data.get(at..at + size).ok_or(Error::Truncated {
            what: "packed integer",
            offset: base + at,
        })?;
        let mut value = [0u8; 8];
        value[..size].copy_from_slice(bytes);
        at += size;
        Ok(u64::from_le_bytes(value))
    };
    let num = read(num_width)?;
    let den = read(den_width)?;
    Ok(Pair {
        num,
        den,
        negative: tag & SIGN != 0,
        len: at,
    })
}

fn width(v: u64) -> (u8, usize) {
    if v <= u8::MAX as u64 {
        (1, 1)
    } else if v <= u16::MAX as u64 {
        (2, 2)
    } else if v <= u32::MAX as u64 {
        (3, 4)
    } else {
        (4, 8)
    }
}

/// Size of the narrowest encoding, as Symbolica's `get_packed_size`.
pub fn pair_size(num: u64, den: u64) -> usize {
    1 + width(num).1 + if den == 1 { 0 } else { width(den).1 }
}

/// Narrowest encoding, as Symbolica's `write_packed` for `(u64, u64)` and
/// `(i64, u64)` (the sign set only on a nonzero magnitude by the caller).
pub fn write_pair(out: &mut Vec<u8>, num: u64, den: u64, negative: bool) {
    let (nw, nb) = width(num);
    let mut tag = nw;
    if negative {
        tag |= SIGN;
    }
    let p = out.len();
    out.push(tag);
    out.extend_from_slice(&num.to_le_bytes()[..nb]);
    if den != 1 {
        let (dw, db) = width(den);
        out[p] |= dw << 4;
        out.extend_from_slice(&den.to_le_bytes()[..db]);
    }
}

/// The narrowest encoding as a small array, for in-place header rewrites.
pub fn encode_pair(num: u64, den: u64) -> ([u8; 17], usize) {
    let mut v = Vec::with_capacity(17);
    write_pair(&mut v, num, den, false);
    let mut out = [0u8; 17];
    out[..v.len()].copy_from_slice(&v);
    (out, v.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrowest_widths_and_round_trip() {
        for &(n, d) in &[
            (0u64, 1u64),
            (5, 1),
            (255, 2),
            (256, 255),
            (65535, 65536),
            (1 << 32, 1),
            (u64::MAX, u64::MAX),
        ] {
            let mut v = Vec::new();
            write_pair(&mut v, n, d, false);
            assert_eq!(v.len(), pair_size(n, d));
            let p = read_pair(&v, 0).unwrap();
            assert_eq!((p.num, p.den, p.len, p.negative), (n, d, v.len(), false));
        }
        let mut v = Vec::new();
        write_pair(&mut v, 7, 1, true);
        assert_eq!(v, [U8_NUM | SIGN, 7]);
        assert!(read_pair(&[0x05, 1], 0).is_err());
        assert!(read_pair(&[0x02, 1], 0).is_err());
        assert!(read_pair(&[0x51, 1], 0).is_err());
    }
}
