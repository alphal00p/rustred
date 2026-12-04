//! memlow1 with walk1 (2026-12-04): the compact stored form of an indexed
//! polynomial, the storage half of the one prepared-term form (memlow1 owns
//! this storage; walk1's evaluation reads it).
//!
//! A [`CompactPoly`] holds a polynomial in ONE base variable (`d`, variable
//! 0) and the index variables (variables 1..), monomial by monomial in
//! Symbolica's order as a structure of arrays: the base exponent (`u8`), the
//! slot of the monomial's DISTINCT index part (`u32`) and the coefficient
//! (`i64`, or [`ESCAPE`] for a coefficient kept in [`CompactPoly::escapes`],
//! sorted by monomial position so that a cursor reads them in order). The
//! distinct index parts are sparse `(index position, exponent)` pairs, stored
//! once per polynomial. [`CompactPoly::rebuild`] gives back the very same
//! polynomial (same monomials, order and integer variants).
//!
//! Size: ~13 B per monomial plus the distinct index parts, against today's
//! `Integer` (24 B) plus a dense `u16` exponent vector (2 B per variable,
//! 21 variables on the 5-loop owners, ~87 % of them zero).
#![allow(dead_code)] // data only until walk1's evaluation and the prepared-term integration read it
use std::collections::HashMap;

use symbolica::prelude::Integer;

use crate::algebra::CoefficientPolynomial;

/// The coefficient marker of a monomial whose coefficient is an escape
/// (not a `Single` integer, or `Single(i64::MIN)` itself).
pub(crate) const ESCAPE: i64 = i64::MIN;

/// What the evaluation's bit bound needs, computed once at compile time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompactSummary {
    pub nterms: u32,
    /// Largest coefficient bit length (escapes included).
    pub max_coefficient_bits: u64,
    /// Largest exponent of the base variable.
    pub max_base_exponent: u8,
    /// Largest exponent of each index variable (index position order).
    pub max_index_exponents: Box<[u8]>,
}

/// The compact stored form of a polynomial (see the module documentation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompactPoly {
    /// Per monomial: the base (`d`) exponent.
    pub base_exponents: Box<[u8]>,
    /// Per monomial: the slot of its distinct index part.
    pub slots: Box<[u32]>,
    /// Per monomial: the coefficient, or [`ESCAPE`].
    pub coefficients: Box<[i64]>,
    /// The escaped coefficients, `(monomial position, value)`, by position.
    pub escapes: Box<[(u32, Integer)]>,
    /// Distinct index part `s` = `pairs[offsets[s]..offsets[s + 1]]`.
    pub offsets: Box<[u32]>,
    /// `(index position, exponent)`, index positions increasing within a part.
    pub pairs: Box<[(u8, u8)]>,
    pub summary: CompactSummary,
}

fn bits(value: &Integer) -> u64 {
    match value {
        Integer::Single(v) => u64::from(i64::BITS - v.unsigned_abs().leading_zeros()),
        Integer::Double(v) => u64::from(i128::BITS - v.get().unsigned_abs().leading_zeros()),
        Integer::Large(v) => u64::from(v.significant_bits()),
    }
}

impl CompactPoly {
    /// The compact form of `p` (variables: the base variable `d`, then the
    /// index variables). `None` (keep the raw path) unless `p` has exactly
    /// `base_count == 1` base variable, at most 256 index variables, every
    /// exponent fits `u8` and the counts fit `u32`.
    pub(crate) fn compile(p: &CoefficientPolynomial, base_count: usize) -> Option<Self> {
        let nvars = p.nvars();
        if base_count != 1 || nvars < 1 || nvars - 1 > 256 {
            return None;
        }
        let k = nvars - 1;
        let n = p.coefficients.len();
        u32::try_from(n).ok()?;
        let mut base_exponents = Vec::with_capacity(n);
        let mut slots = Vec::with_capacity(n);
        let mut coefficients = Vec::with_capacity(n);
        let mut escapes = Vec::new();
        let mut parts: HashMap<Vec<(u8, u8)>, u32> = HashMap::new();
        let mut offsets = vec![0_u32];
        let mut pairs = Vec::new();
        let mut max_index_exponents = vec![0_u8; k];
        let (mut max_base_exponent, mut max_coefficient_bits) = (0_u8, 0_u64);
        let mut part = Vec::with_capacity(8);
        for (j, value) in p.coefficients.iter().enumerate() {
            let e = &p.exponents[j * nvars..(j + 1) * nvars];
            let base = u8::try_from(e[0]).ok()?;
            part.clear();
            for (i, &x) in e[1..].iter().enumerate() {
                if x != 0 {
                    let x = u8::try_from(x).ok()?;
                    part.push((u8::try_from(i).ok()?, x));
                    max_index_exponents[i] = max_index_exponents[i].max(x);
                }
            }
            let slot = match parts.get(&part) {
                Some(&slot) => slot,
                None => {
                    let slot = u32::try_from(offsets.len() - 1).ok()?;
                    pairs.extend_from_slice(&part);
                    offsets.push(u32::try_from(pairs.len()).ok()?);
                    parts.insert(part.clone(), slot);
                    slot
                }
            };
            base_exponents.push(base);
            slots.push(slot);
            match value {
                Integer::Single(v) if *v != ESCAPE => coefficients.push(*v),
                other => {
                    coefficients.push(ESCAPE);
                    escapes.push((j as u32, other.clone()));
                }
            }
            max_base_exponent = max_base_exponent.max(base);
            max_coefficient_bits = max_coefficient_bits.max(bits(value));
        }
        Some(Self {
            base_exponents: base_exponents.into_boxed_slice(),
            slots: slots.into_boxed_slice(),
            coefficients: coefficients.into_boxed_slice(),
            escapes: escapes.into_boxed_slice(),
            offsets: offsets.into_boxed_slice(),
            pairs: pairs.into_boxed_slice(),
            summary: CompactSummary {
                nterms: n as u32,
                max_coefficient_bits,
                max_base_exponent,
                max_index_exponents: max_index_exponents.into_boxed_slice(),
            },
        })
    }

    /// The number of monomials.
    pub(crate) fn nterms(&self) -> usize {
        self.coefficients.len()
    }

    /// The distinct index part of `slot`.
    pub(crate) fn part(&self, slot: u32) -> &[(u8, u8)] {
        let s = slot as usize;
        &self.pairs[self.offsets[s] as usize..self.offsets[s + 1] as usize]
    }

    /// The polynomial this form was compiled from, on `template`'s context
    /// (variables and ring; `template` itself is not read otherwise): the very
    /// same monomials in the same order with the same integer variants.
    pub(crate) fn rebuild(&self, template: &CoefficientPolynomial) -> CoefficientPolynomial {
        let nvars = template.nvars();
        let n = self.nterms();
        let mut out = template.zero_with_capacity(n);
        out.exponents.reserve_exact(n * nvars);
        let mut escapes = self.escapes.iter();
        for j in 0..n {
            let start = out.exponents.len();
            out.exponents.resize(start + nvars, 0);
            out.exponents[start] = u16::from(self.base_exponents[j]);
            for &(i, x) in self.part(self.slots[j]) {
                out.exponents[start + 1 + i as usize] = u16::from(x);
            }
            let value = if self.coefficients[j] == ESCAPE {
                escapes.next().expect("an escape per ESCAPE marker").1.clone()
            } else {
                Integer::Single(self.coefficients[j])
            };
            out.coefficients.push(value);
        }
        out
    }

    /// Heap bytes of this form (the boxed slices; escapes counted at their
    /// `Integer` size, big-integer limbs not included).
    pub(crate) fn heap_bytes(&self) -> usize {
        self.base_exponents.len()
            + self.slots.len() * 4
            + self.coefficients.len() * 8
            + self.escapes.len() * std::mem::size_of::<(u32, Integer)>()
            + self.offsets.len() * 4
            + self.pairs.len() * 2
            + self.summary.max_index_exponents.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::algebra::IndexedCoefficientContext;

    fn context() -> IndexedCoefficientContext {
        let base = crate::algebra::CoefficientContext::new(["d"]);
        IndexedCoefficientContext::try_new(&base, "compact-poly", 3).unwrap()
    }

    fn poly(c: &IndexedCoefficientContext, terms: &[(i128, [u16; 4])]) -> CoefficientPolynomial {
        let zero = c.zero().raw().numerator.clone();
        assert_eq!(zero.nvars(), 4, "d then the three indices");
        let mut p = zero.zero();
        for (value, exponents) in terms {
            p.append_monomial(Integer::from(*value), exponents);
        }
        p
    }

    #[test]
    fn a_compiled_polynomial_rebuilds_to_itself() {
        let c = context();
        let big = (i128::from(i64::MAX) + 5) * 3;
        for terms in [
            vec![],
            vec![(7, [0, 0, 0, 0])],
            vec![(1, [2, 1, 0, 3]), (-4, [0, 1, 0, 3]), (big, [1, 0, 0, 0]), (i128::from(i64::MIN), [0, 0, 2, 0])],
            vec![(3, [1, 1, 1, 1]), (5, [0, 1, 1, 1]), (-1, [2, 1, 1, 1]), (9, [0, 0, 0, 1])],
        ] {
            let p = poly(&c, &terms);
            let compact = CompactPoly::compile(&p, 1).expect("compiles");
            let back = compact.rebuild(&p);
            assert_eq!(back, p);
            assert_eq!(back.coefficients, p.coefficients);
            assert_eq!(back.exponents, p.exponents);
            assert_eq!(compact.nterms(), p.nterms());
        }
    }

    #[test]
    fn the_summary_and_the_shared_index_parts() {
        let c = context();
        let big = (i128::from(i64::MAX) + 5) * 3;
        let p = poly(&c, &[(3, [1, 1, 0, 2]), (5, [0, 1, 0, 2]), (big, [4, 0, 7, 0])]);
        let compact = CompactPoly::compile(&p, 1).unwrap();
        assert_eq!(compact.summary.nterms, 3);
        assert_eq!(compact.summary.max_base_exponent, 4);
        assert_eq!(&*compact.summary.max_index_exponents, &[1, 7, 2]);
        // (2^63 - 1 + 5) * 3 ~ 1.5 * 2^64: 65 bits
        assert_eq!(compact.summary.max_coefficient_bits, 65);
        // two monomials share the index part n1 n3^2
        assert_eq!(compact.offsets.len(), 3);
        assert_eq!(compact.escapes.len(), 1);
    }

    #[test]
    fn compile_refuses_what_it_cannot_hold() {
        let c = context();
        let p = poly(&c, &[(1, [0, 256, 0, 0])]);
        assert!(CompactPoly::compile(&p, 1).is_none());
        let q = poly(&c, &[(1, [256, 0, 0, 0])]);
        assert!(CompactPoly::compile(&q, 1).is_none());
        let r = poly(&c, &[(1, [1, 0, 0, 0])]);
        assert!(CompactPoly::compile(&r, 2).is_none());
    }
}
