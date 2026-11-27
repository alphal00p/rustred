//! The direct solver: one linear solve, at a numeric point, for a SET of target integrals.
//!
//! RustRed's tables reduce an integral by parametric rules found once per topology. Where a table cannot reach
//! (the hardest five-loop keys), this module reduces a given set of targets to master integrals by a Laporta-type
//! system made for them, evaluated at one numeric point `(d, p)`:
//!
//! - [`System`]: the IBP rows of one family (RustRed's own [`crate::solver::SourceSystem`], converted once per
//!   prime into modular templates), its zero sectors ([`crate::sector::zero::Analyzer`]) and the symmetry images
//!   of its sectors (the engine's authenticated automorphisms);
//! - [`learn`]: sector by sector. A TOP-DOWN pass decides, for every sector that something is demanded of, the
//!   seeds (a box around the demand, widened until every demanded integral reduces to masters on the sector's
//!   maximal cut) and keeps only the rows the demanded integrals' reduction uses; the sub-sector terms of those rows
//!   are the demand on the sub-sectors. A BOTTOM-UP pass then computes the numbers: a sector's rows are reduced
//!   only after every sub-sector integral in them has been expressed through masters, so rows carry master
//!   coefficients, never sub-sector tails. The result of the first pass is a [`Plan`];
//! - [`replay`]: the bottom-up pass alone at another point, with the plan's rows and pivots (no search);
//! - [`SectorServer`]: a sector may instead be served from outside (the table route at the same point).
//!
//! Every number is modulo one prime at one value of `d`. Exactness in `d` comes from many points and the
//! reconstruction of `reduction::ordered_reduction::modular` (not part of this module).

mod elim;
mod plan;
mod report;
mod solve;
mod system;
#[cfg(test)]
mod tests;

use std::fmt;

use symbolica::domains::finite_field::{FiniteFieldCore, FiniteFieldElement, Zp64};
use symbolica::domains::{Field, Ring, RingOps};

pub use plan::{PLAN_SCHEMA, PLAN_VERSION, Plan, PlanBlock, PlanRow};
pub use solve::{
    BlockStats, LearnOptions, LearnStats, MasterRef, ReplayStats, SectorServer, SeedMode, Solution,
    SymmetryMode, keys_in_box, keys_in_cell, learn, replay,
};
pub use report::{learn_stats_json, replay_stats_json, solution_json, solution_tsv};
pub use system::{SymmetrySource, System};

/// Largest number of slots (propagators and numerators) of a family: six loops have 27.
pub const MAX_ARITY: usize = 28;

/// The default sample point of the engine's modular probe: `d0` of `rr_node` (prime 2^61-1, sample seed 0).
pub const ENGINE_D0: u64 = 1_685_832_758_911_667_695;
/// The engine's probe prime 2^61-1.
pub const ENGINE_PRIME: u64 = (1 << 61) - 1;

/// Failures of the direct solver. Every failure names what it is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirectError {
    /// Malformed input (family, key, option, plan file).
    Input(String),
    /// A sector's demand was not reduced to masters within the seed bound.
    NotClosed {
        sector: String,
        integral: String,
        open: usize,
        bound: String,
    },
    /// A pivot vanished at this point (or a row became a pivot elsewhere): the point is unlucky for the plan.
    Unlucky(String),
    /// The sector server failed.
    Server(String),
}

impl fmt::Display for DirectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Input(s) => write!(f, "direct: {s}"),
            Self::NotClosed {
                sector,
                integral,
                open,
                bound,
            } => write!(
                f,
                "direct: sector {sector} not closed: {open} demanded integrals still reduce to non-masters (first: {integral}) at the bound {bound}"
            ),
            Self::Unlucky(s) => write!(f, "direct: unlucky point: {s}"),
            Self::Server(s) => write!(f, "direct: sector server: {s}"),
        }
    }
}

impl std::error::Error for DirectError {}

/// A numeric point: `d` as an element of `Z_p`, and the prime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub d: u64,
    pub prime: u64,
}

impl Point {
    pub fn new(d: u64, prime: u64) -> Result<Self, DirectError> {
        if prime < 3 || prime % 2 == 0 || prime >= 1 << 63 {
            return Err(DirectError::Input(format!(
                "prime {prime}: an odd prime below 2^63 is required"
            )));
        }
        Ok(Self {
            d: d % prime,
            prime,
        })
    }

    /// The engine's probe point (`ENGINE_D0`, 2^61-1).
    pub fn engine() -> Self {
        Self {
            d: ENGINE_D0,
            prime: ENGINE_PRIME,
        }
    }

    /// `d = numerator / denominator` modulo `prime`.
    pub fn rational(numerator: i64, denominator: i64, prime: u64) -> Result<Self, DirectError> {
        let f = Fp::new(prime);
        let n = f.from_i64(numerator);
        let den = f.from_i64(denominator);
        if f.is_zero(den) {
            return Err(DirectError::Input("d has a zero denominator modulo p".into()));
        }
        Self::new(f.value(f.mul(n, f.inv(den))), prime)
    }
}

/// An element of `Z_p` (Montgomery form of Symbolica's `Zp64`).
pub type Fe = FiniteFieldElement<u64>;

/// `Z_p` with the few operations the solver uses, by value.
#[derive(Clone, Debug)]
pub struct Fp {
    field: Zp64,
}

impl Fp {
    pub fn new(prime: u64) -> Self {
        Self {
            field: Zp64::new(prime),
        }
    }
    #[inline(always)]
    pub fn prime(&self) -> u64 {
        self.field.get_prime()
    }
    #[inline(always)]
    pub fn zero(&self) -> Fe {
        <Zp64 as Ring>::zero(&self.field)
    }
    #[inline(always)]
    pub fn one(&self) -> Fe {
        <Zp64 as Ring>::one(&self.field)
    }
    #[inline(always)]
    pub fn is_zero(&self, a: Fe) -> bool {
        <Zp64 as Ring>::is_zero(&self.field, &a)
    }
    #[inline(always)]
    pub fn add(&self, a: Fe, b: Fe) -> Fe {
        <Zp64 as RingOps<Fe>>::add(&self.field, a, b)
    }
    #[inline(always)]
    pub fn sub(&self, a: Fe, b: Fe) -> Fe {
        <Zp64 as RingOps<Fe>>::sub(&self.field, a, b)
    }
    #[inline(always)]
    pub fn mul(&self, a: Fe, b: Fe) -> Fe {
        <Zp64 as RingOps<Fe>>::mul(&self.field, a, b)
    }
    #[inline(always)]
    pub fn neg(&self, a: Fe) -> Fe {
        <Zp64 as RingOps<Fe>>::neg(&self.field, a)
    }
    pub fn inv(&self, a: Fe) -> Fe {
        <Zp64 as Field>::inv(&self.field, &a)
    }
    #[inline(always)]
    pub fn element(&self, v: u64) -> Fe {
        self.field.to_element(v % self.prime())
    }
    #[inline(always)]
    pub fn value(&self, a: Fe) -> u64 {
        self.field.from_element(&a)
    }
    pub fn from_i64(&self, v: i64) -> Fe {
        let p = self.prime() as i128;
        self.element((i128::from(v)).rem_euclid(p) as u64)
    }
    pub(crate) fn zp(&self) -> &Zp64 {
        &self.field
    }
}

/// One integral of a family: its slot powers (propagators first or in any order; the family decides).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Key(pub [i8; MAX_ARITY]);

impl Key {
    pub fn from_powers(powers: &[i64]) -> Result<Self, DirectError> {
        if powers.len() > MAX_ARITY {
            return Err(DirectError::Input(format!(
                "{} slots: at most {MAX_ARITY}",
                powers.len()
            )));
        }
        let mut k = [0i8; MAX_ARITY];
        for (slot, &p) in powers.iter().enumerate() {
            k[slot] = i8::try_from(p)
                .map_err(|_| DirectError::Input(format!("power {p} out of range")))?;
        }
        Ok(Self(k))
    }

    /// The powers of the first `n` slots.
    pub fn powers(&self, n: usize) -> &[i8] {
        &self.0[..n]
    }

    pub fn to_vec(&self, n: usize) -> Vec<i64> {
        self.0[..n].iter().map(|&v| i64::from(v)).collect()
    }

    /// Slots with power >= 1, as bits.
    pub fn support(&self, n: usize) -> u32 {
        let mut m = 0u32;
        for (slot, &v) in self.0[..n].iter().enumerate() {
            if v >= 1 {
                m |= 1 << slot;
            }
        }
        m
    }

    /// (dots, rank): sum of (n - 1) over the powers >= 1, sum of -n over the powers <= 0.
    pub fn dots_rank(&self, n: usize) -> (u32, u32) {
        let (mut d, mut r) = (0u32, 0u32);
        for &v in &self.0[..n] {
            if v >= 1 {
                d += (v - 1) as u32;
            } else {
                r += (-v) as u32;
            }
        }
        (d, r)
    }

    /// `a,b,c` text of the first `n` slots.
    pub fn text(&self, n: usize) -> String {
        self.0[..n]
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Parse `a,b,c` (an optional `p<presentation>:` prefix is dropped).
    pub fn parse(text: &str) -> Result<Self, DirectError> {
        let body = match text.split_once(':') {
            Some((_, b)) => b,
            None => text,
        };
        let v: Result<Vec<i64>, _> = body
            .split(',')
            .map(|x| x.trim().parse::<i64>())
            .collect();
        Self::from_powers(&v.map_err(|e| DirectError::Input(format!("key {text:?}: {e}")))?)
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let end = self.0.iter().rposition(|&v| v != 0).map_or(0, |i| i + 1);
        write!(f, "K({})", self.text(end))
    }
}

/// A fast hasher for keys and ids (FxHash multiply-rotate; not for untrusted input).
#[derive(Default, Clone, Copy)]
pub(crate) struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut w = [0u8; 8];
            w[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(w));
        }
    }
    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    #[inline]
    fn write_u32(&mut self, v: u32) {
        self.write_u64(u64::from(v));
    }
    #[inline]
    fn write_u8(&mut self, v: u8) {
        self.write_u64(u64::from(v));
    }
    #[inline]
    fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

pub(crate) type FxMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<FxHasher>>;
pub(crate) type FxSet<K> = std::collections::HashSet<K, std::hash::BuildHasherDefault<FxHasher>>;

/// Text of a sector mask over `n` slots (slot 0 first).
pub fn mask_text(mask: u32, n: usize) -> String {
    (0..n)
        .map(|i| if mask >> i & 1 == 1 { '1' } else { '0' })
        .collect()
}

/// The value of an exact coefficient (a rational function of `d`, or a constant) at `d` modulo `prime`; an error
/// when its denominator vanishes there. The coefficient context must have at most one variable (`d`).
pub fn eval_coefficient(
    c: &crate::algebra::Coefficient,
    d: u64,
    prime: u64,
) -> Result<u64, DirectError> {
    use symbolica::domains::finite_field::ToFiniteField;
    let fp = Fp::new(prime);
    let x = fp.element(d);
    let poly = |p: &crate::algebra::CoefficientPolynomial| -> Result<Fe, DirectError> {
        let mut sum = fp.zero();
        for m in p {
            if m.exponents.len() > 1 && m.exponents[1..].iter().any(|&e| e != 0) {
                return Err(DirectError::Input(
                    "coefficient depends on more than one variable".into(),
                ));
            }
            let e = m.exponents.first().copied().unwrap_or(0);
            let mut t = m.coefficient.to_finite_field(fp.zp());
            for _ in 0..e {
                t = fp.mul(t, x);
            }
            sum = fp.add(sum, t);
        }
        Ok(sum)
    };
    let den = poly(&c.denominator)?;
    if fp.is_zero(den) {
        return Err(DirectError::Unlucky(format!(
            "a coefficient has a pole at d = {d} modulo {prime}"
        )));
    }
    Ok(fp.value(fp.mul(poly(&c.numerator)?, fp.inv(den))))
}

/// Peak resident memory of this process (VmHWM) in bytes, 0 when unavailable.
pub fn peak_rss_bytes() -> u64 {
    rss_field("VmHWM:")
}

/// Current resident memory of this process (VmRSS) in bytes, 0 when unavailable.
pub fn rss_bytes() -> u64 {
    rss_field("VmRSS:")
}

fn rss_field(field: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|t| {
            t.lines()
                .find(|l| l.starts_with(field))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        })
        .map_or(0, |kb| kb * 1024)
}
