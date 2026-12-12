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
//!
//! compact-poly-land (2026-12-12): a [`CompactIndexedPolynomial`] is an indexed
//! polynomial held ONLY in this form (the stored form of the prepared
//! coefficient parts by default): its context and variable map without
//! monomials, plus the compact monomials. [`census`] counts the live bytes of
//! the prepared parts by form (`RUSTRED_P_COMPACT_CENSUS=1`).
#![allow(dead_code)] // the summary's fields not read by the evaluation stay for diagnostics and tests
use std::collections::HashMap;
use std::sync::Arc;

use symbolica::prelude::Integer;

use crate::algebra::{CoefficientPolynomial, IndexedPolynomial};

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

    /// `self.rebuild(p) == *p` for a `p` on the variable map this form was
    /// compiled on, without building the polynomial: the same monomials in
    /// the same order with the same integer variants.
    pub(crate) fn matches(&self, p: &CoefficientPolynomial) -> bool {
        let nvars = p.nvars();
        if p.coefficients.len() != self.nterms() {
            return false;
        }
        let mut escapes = self.escapes.iter();
        for (j, value) in p.coefficients.iter().enumerate() {
            let Some((&base, indices)) = p.exponents[j * nvars..(j + 1) * nvars].split_first() else {
                return false;
            };
            if base != u16::from(self.base_exponents[j]) {
                return false;
            }
            // the part's pairs are the nonzero index exponents (positions distinct, exponents nonzero)
            let part = self.part(self.slots[j]);
            if indices.iter().filter(|&&x| x != 0).count() != part.len()
                || !part
                    .iter()
                    .all(|&(position, exponent)| indices.get(usize::from(position)) == Some(&u16::from(exponent)))
            {
                return false;
            }
            let equal = if self.coefficients[j] == ESCAPE {
                escapes.next().is_some_and(|(_, escaped)| escaped == value)
            } else {
                *value == Integer::Single(self.coefficients[j])
            };
            if !equal {
                return false;
            }
        }
        true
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

/// compact-poly-land: an indexed polynomial held only in its compact form.
/// `shape` is the polynomial's context seal and variable map without
/// monomials (no heap); `compact` its monomials. Equality is the rebuilt
/// polynomial's (see [`Self::matches`]).
#[derive(Clone, Debug)]
pub(crate) struct CompactIndexedPolynomial {
    shape: IndexedPolynomial,
    compact: CompactPoly,
}

impl CompactIndexedPolynomial {
    /// The compact form of `p` ([`CompactPoly::compile`], variable 0 as the
    /// base variable); `None` when the form refuses `p`. Lossless whatever
    /// the context's base variables: the compact evaluation itself serves one
    /// base variable and rebuilds otherwise.
    pub(crate) fn compile(p: &IndexedPolynomial) -> Option<Self> {
        let compact = CompactPoly::compile(&p.raw, 1)?;
        let shape = IndexedPolynomial {
            raw: p.raw.zero(),
            context: Arc::clone(&p.context),
        };
        Some(Self { shape, compact })
    }

    pub(crate) fn compact(&self) -> &CompactPoly {
        &self.compact
    }

    /// The context and the variable map (a polynomial without monomials).
    pub(crate) fn shape(&self) -> &IndexedPolynomial {
        &self.shape
    }

    /// The polynomial this form was compiled from (same monomials, order,
    /// integer variants, variable map and context).
    pub(crate) fn rebuild(&self) -> IndexedPolynomial {
        IndexedPolynomial {
            raw: self.rebuild_raw(),
            context: Arc::clone(&self.shape.context),
        }
    }

    /// [`Self::rebuild`]'s raw polynomial.
    pub(crate) fn rebuild_raw(&self) -> CoefficientPolynomial {
        self.compact.rebuild(&self.shape.raw)
    }

    /// The zero polynomial (no monomials).
    pub(crate) fn is_zero(&self) -> bool {
        self.compact.nterms() == 0
    }

    /// `self.rebuild() == *p`, without rebuilding when the variable maps agree.
    pub(crate) fn matches(&self, p: &IndexedPolynomial) -> bool {
        self.shape.context == p.context && self.matches_raw(&p.raw)
    }

    /// `self.rebuild_raw() == *p`, without rebuilding when the variable maps
    /// agree (Symbolica compares polynomials on different maps as constants
    /// only).
    pub(crate) fn matches_raw(&self, p: &CoefficientPolynomial) -> bool {
        if self.shape.raw.variables() != p.variables() {
            return self.rebuild_raw() == *p;
        }
        self.compact.matches(p)
    }
}

impl PartialEq for CompactIndexedPolynomial {
    fn eq(&self, other: &Self) -> bool {
        if self.shape.context != other.shape.context {
            return false;
        }
        if self.shape.raw.variables() != other.shape.raw.variables() {
            return self.rebuild() == other.rebuild();
        }
        // compile is deterministic and lossless: equal forms <=> equal polynomials
        self.compact == other.compact
    }
}

impl Eq for CompactIndexedPolynomial {}

/// compact-poly-land: the live bytes of the prepared coefficient parts by
/// stored form (`RUSTRED_P_COMPACT_CENSUS=1`; one line with the
/// `RUSTRED_P_PHASE_STATS=1` phase lines). Raw: the `Integer` and exponent
/// vectors' capacity plus big-integer limbs; compact: [`CompactPoly::heap_bytes`]
/// plus the escapes' limbs. GB = 1e9 B. Off: one cached flag per update.
pub(crate) mod census {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

    use symbolica::prelude::Integer;

    use super::CompactIndexedPolynomial;
    use crate::algebra::IndexedPolynomial;

    /// Live bytes, parts and monomials of the raw (0) and compact (1) form.
    static BYTES: [AtomicI64; 2] = [AtomicI64::new(0), AtomicI64::new(0)];
    static PARTS: [AtomicI64; 2] = [AtomicI64::new(0), AtomicI64::new(0)];
    static MONOMIALS: [AtomicI64; 2] = [AtomicI64::new(0), AtomicI64::new(0)];
    /// Peak of each form and of their sum.
    static PEAK: [AtomicI64; 3] = [AtomicI64::new(0), AtomicI64::new(0), AtomicI64::new(0)];

    pub(crate) fn enabled() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var("RUSTRED_P_COMPACT_CENSUS").as_deref() == Ok("1"))
    }

    fn limbs(value: &Integer) -> i64 {
        match value {
            Integer::Large(v) => (u64::from(v.significant_bits()).div_ceil(64) * 8) as i64,
            _ => 0,
        }
    }

    fn update(form: usize, bytes: i64, monomials: i64, sign: i64) {
        let now = BYTES[form].fetch_add(sign * bytes, Relaxed) + sign * bytes;
        PARTS[form].fetch_add(sign, Relaxed);
        MONOMIALS[form].fetch_add(sign * monomials, Relaxed);
        if sign > 0 {
            PEAK[form].fetch_max(now, Relaxed);
            PEAK[2].fetch_max(BYTES[0].load(Relaxed) + BYTES[1].load(Relaxed), Relaxed);
        }
    }

    /// Count (`sign` 1) or release (`sign` -1) a raw part.
    pub(crate) fn raw(p: &IndexedPolynomial, sign: i64) {
        if !enabled() {
            return;
        }
        let r = &p.raw;
        let bytes = (r.coefficients.capacity() * std::mem::size_of::<Integer>()) as i64
            + (r.exponents.capacity() * std::mem::size_of::<u16>()) as i64
            + r.coefficients.iter().map(limbs).sum::<i64>();
        update(0, bytes, r.coefficients.len() as i64, sign);
    }

    /// Count (`sign` 1) or release (`sign` -1) a compact part.
    pub(crate) fn compact(c: &CompactIndexedPolynomial, sign: i64) {
        if !enabled() {
            return;
        }
        let c = c.compact();
        let bytes = c.heap_bytes() as i64 + c.escapes.iter().map(|(_, v)| limbs(v)).sum::<i64>();
        update(1, bytes, c.nterms() as i64, sign);
    }

    /// The census line (live and peak bytes by form).
    pub(crate) fn line() -> String {
        let gb = |v: &AtomicI64| v.load(Relaxed) as f64 / 1e9;
        format!(
            "rustred compact-terms census: raw {:.3} GB ({} parts, {} monomials) | compact {:.3} GB ({} parts, {} \
             monomials) | peak raw {:.3} compact {:.3} total {:.3} GB",
            gb(&BYTES[0]),
            PARTS[0].load(Relaxed),
            MONOMIALS[0].load(Relaxed),
            gb(&BYTES[1]),
            PARTS[1].load(Relaxed),
            MONOMIALS[1].load(Relaxed),
            gb(&PEAK[0]),
            gb(&PEAK[1]),
            gb(&PEAK[2]),
        )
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

    /// compact-poly-land: `matches` is `rebuild(p) == p` without building it:
    /// true for the polynomial a form came from, false for any other one
    /// (another coefficient, integer variant, exponent, index part or length).
    #[test]
    fn matches_is_rebuild_equality() {
        let c = context();
        let big = (i128::from(i64::MAX) + 5) * 3;
        let polynomials: Vec<CoefficientPolynomial> = [
            vec![],
            vec![(7, [0, 0, 0, 0])],
            vec![(1, [2, 1, 0, 3]), (-4, [0, 1, 0, 3]), (big, [1, 0, 0, 0]), (i128::from(i64::MIN), [0, 0, 2, 0])],
            vec![(1, [2, 1, 0, 3]), (-4, [0, 1, 0, 3]), (big + 1, [1, 0, 0, 0]), (i128::from(i64::MIN), [0, 0, 2, 0])],
            vec![(1, [2, 1, 0, 3]), (-4, [0, 1, 0, 3]), (big, [1, 0, 0, 0])],
            vec![(3, [1, 1, 1, 1]), (5, [0, 1, 1, 1]), (-1, [2, 1, 1, 1]), (9, [0, 0, 0, 1])],
            vec![(3, [1, 1, 1, 1]), (5, [0, 1, 1, 1]), (-1, [2, 1, 1, 1]), (9, [0, 0, 1, 0])],
            vec![(3, [1, 1, 1, 1]), (5, [0, 1, 1, 1]), (-1, [2, 1, 1, 2]), (9, [0, 0, 0, 1])],
            vec![(3, [1, 1, 1, 1]), (5, [0, 1, 1, 1]), (-1, [3, 1, 1, 1]), (9, [0, 0, 0, 1])],
            vec![(i128::from(i64::MAX), [255, 255, 255, 255])],
            vec![(i128::from(i64::MAX) + 1, [255, 255, 255, 255])],
        ]
        .iter()
        .map(|terms| poly(&c, terms))
        .collect();
        for (i, p) in polynomials.iter().enumerate() {
            let compact = CompactPoly::compile(p, 1).expect("compiles");
            for (j, q) in polynomials.iter().enumerate() {
                assert_eq!(compact.matches(q), compact.rebuild(q) == *q, "{i} vs {j}");
                assert_eq!(compact.matches(q), i == j, "{i} vs {j}");
            }
        }
    }

    /// compact-poly-land: an indexed polynomial held only compact keeps no
    /// monomial of the raw form and rebuilds to it; equality is the
    /// polynomial's (also against another context).
    #[test]
    fn a_compact_indexed_polynomial_holds_no_raw_monomials() {
        let c = context();
        let p = poly(&c, &[(3, [1, 1, 0, 2]), (5, [0, 1, 0, 2]), (-2, [4, 0, 7, 0])]);
        let q = poly(&c, &[(3, [1, 1, 0, 2]), (5, [0, 1, 0, 2]), (-2, [4, 0, 6, 0])]);
        let seal = c.zero().split_sealed().0.context;
        let indexed = |raw: &CoefficientPolynomial| IndexedPolynomial { raw: raw.clone(), context: Arc::clone(&seal) };
        let (ip, iq) = (indexed(&p), indexed(&q));
        let cp = CompactIndexedPolynomial::compile(&ip).unwrap();
        let cq = CompactIndexedPolynomial::compile(&iq).unwrap();
        assert_eq!((cp.shape().raw.nterms(), cp.shape().raw.coefficients.capacity(), cp.shape().raw.exponents.capacity()), (0, 0, 0));
        assert_eq!(cp.rebuild(), ip);
        assert!(cp.matches(&ip) && !cp.matches(&iq) && cq.matches(&iq));
        assert!(cp == cp.clone() && cp != cq);
        let other = IndexedPolynomial { raw: p.clone(), context: Arc::new(format!("{seal}-other")) };
        assert!(!cp.matches(&other));
        assert!(cp != CompactIndexedPolynomial::compile(&other).unwrap());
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
