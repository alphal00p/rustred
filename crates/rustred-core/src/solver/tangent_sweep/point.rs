//! One numeric point: a prime and a value of every family parameter.

use symbolica::domains::finite_field::{FiniteFieldCore, FiniteFieldElement, ToFiniteField, Zp64};
use symbolica::domains::{Ring, RingOps};
use symbolica::prelude::Integer;

use crate::algebra::Coefficient;
use crate::family::IntegralFamily;

use super::super::SolverError;

/// An element of the prime field, in Symbolica's Montgomery form.
pub(crate) type Fe = FiniteFieldElement<u64>;

/// Arithmetic modulo one prime: Symbolica's `Zp64`, with the engine's vector
/// kernel for dense row updates.
#[derive(Clone)]
pub(crate) struct Arith {
    field: Zp64,
    vector: bool,
    prime: u64,
    /// `- 1 / prime` modulo `2^64`.
    neg_inverse: u64,
}

/// A sum of products that has not been reduced ([`Arith::defer`]): a number
/// below `2^64` times the prime.
pub(crate) type Deferred = u128;

/// The Montgomery residue of an element.
#[inline(always)]
fn raw(value: Fe) -> u64 {
    const {
        assert!(std::mem::size_of::<Fe>() == 8 && std::mem::align_of::<Fe>() == 8);
    }
    // SAFETY: the element is one 64-bit word (its Montgomery residue); the
    // vector kernel of the engine reads it the same way.
    unsafe { std::mem::transmute::<Fe, u64>(value) }
}

/// The Montgomery residues of a row.
fn raw_slice(row: &[Fe]) -> &[u64] {
    // SAFETY: the element is one 64-bit word (see `raw`).
    unsafe { std::slice::from_raw_parts(row.as_ptr().cast::<u64>(), row.len()) }
}

/// The Montgomery residues of a row, which must stay below the prime.
fn raw_slice_mut(row: &mut [Fe]) -> &mut [u64] {
    // SAFETY: the element is one 64-bit word (see `raw`).
    unsafe { std::slice::from_raw_parts_mut(row.as_mut_ptr().cast::<u64>(), row.len()) }
}

/// The element of a Montgomery residue below the prime.
#[inline(always)]
fn from_raw(value: u64) -> Fe {
    // SAFETY: as in `raw`.
    unsafe { std::mem::transmute::<u64, Fe>(value) }
}

impl Arith {
    fn new(prime: u64) -> Self {
        let field = Zp64::new(prime);
        // The inverse of an odd number modulo 2^64, by Newton's iteration.
        let inverse = (0..6).fold(prime, |inverse, _| {
            inverse.wrapping_mul(2u64.wrapping_sub(prime.wrapping_mul(inverse)))
        });
        Self {
            vector: super::axpy::vector(),
            field,
            prime,
            neg_inverse: inverse.wrapping_neg(),
        }
    }

    /// The prime of the field.
    pub(crate) fn prime(&self) -> u64 {
        self.prime
    }

    #[inline(always)]
    pub(crate) fn zero(&self) -> Fe {
        Ring::zero(&self.field)
    }

    #[inline(always)]
    pub(crate) fn one(&self) -> Fe {
        Ring::one(&self.field)
    }

    #[inline(always)]
    pub(crate) fn is_zero(&self, a: Fe) -> bool {
        Ring::is_zero(&self.field, &a)
    }

    #[inline(always)]
    pub(crate) fn add(&self, a: Fe, b: Fe) -> Fe {
        RingOps::add(&self.field, a, b)
    }

    #[inline(always)]
    pub(crate) fn sub(&self, a: Fe, b: Fe) -> Fe {
        RingOps::sub(&self.field, a, b)
    }

    #[inline(always)]
    pub(crate) fn mul(&self, a: Fe, b: Fe) -> Fe {
        RingOps::mul(&self.field, a, b)
    }

    #[inline(always)]
    pub(crate) fn neg(&self, a: Fe) -> Fe {
        RingOps::neg(&self.field, a)
    }

    /// `a + b c`.
    #[inline(always)]
    pub(crate) fn add_mul(&self, a: Fe, b: Fe, c: Fe) -> Fe {
        self.add(a, self.mul(b, c))
    }

    /// `a - b c`.
    #[inline(always)]
    pub(crate) fn sub_mul(&self, a: Fe, b: Fe, c: Fe) -> Fe {
        self.sub(a, self.mul(b, c))
    }

    /// The canonical residue of an element.
    #[inline]
    fn plain(&self, value: Fe) -> u64 {
        raw(self.settle(u128::from(raw(value))))
    }

    /// `sum += a b`, reduced later ([`Self::settle`]). The prime is below
    /// `2^63`, so a sum below `2^64` times the prime plus a product fits.
    #[inline(always)]
    pub(crate) fn defer(&self, sum: &mut Deferred, a: Fe, b: Fe) {
        let total = *sum + u128::from(raw(a)) * u128::from(raw(b));
        let high = (total >> 64) as u64;
        let reduced = high.wrapping_sub(self.prime);
        let high = if high >= self.prime { reduced } else { high };
        *sum = (u128::from(high) << 64) | u128::from(total as u64);
    }

    /// An element as a deferred sum.
    #[inline(always)]
    pub(crate) fn deferred(&self, value: Fe) -> Deferred {
        u128::from(raw(value)) * u128::from(raw(self.one()))
    }

    /// The element of a deferred sum.
    #[inline(always)]
    pub(crate) fn settle(&self, sum: Deferred) -> Fe {
        let factor = (sum as u64).wrapping_mul(self.neg_inverse);
        let value = ((sum + u128::from(factor) * u128::from(self.prime)) >> 64) as u64;
        from_raw(if value >= self.prime {
            value - self.prime
        } else {
            value
        })
    }

    /// The inverse of a nonzero element.
    pub(crate) fn inv(&self, a: Fe) -> Option<Fe> {
        Ring::try_inv(&self.field, &a)
    }

    /// `row[j] += factor * source[j]`.
    #[inline]
    pub(crate) fn axpy(&self, row: &mut [Fe], source: &[Fe], factor: Fe) {
        let factor = self.plain(factor);
        super::axpy::update(
            self.prime,
            raw_slice_mut(row),
            Some(raw_slice(source)),
            factor,
            self.vector,
        );
    }

    /// `row[j] *= factor`.
    pub(crate) fn scale(&self, row: &mut [Fe], factor: Fe) {
        let factor = self.plain(factor);
        super::axpy::update(self.prime, raw_slice_mut(row), None, factor, self.vector);
    }

    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn from_u64(&self, value: u64) -> Fe {
        self.field.to_element(value % self.field.get_prime())
    }

    /// A small signed integer.
    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn from_signed(&self, value: i16) -> Fe {
        let magnitude = self.from_u64(u64::from(value.unsigned_abs()));
        if value < 0 {
            self.neg(magnitude)
        } else {
            magnitude
        }
    }

    /// The canonical representative in `[0, p)`.
    pub(crate) fn to_u64(&self, value: Fe) -> u64 {
        self.field.from_element(&value)
    }
}

/// Arithmetic for unit tests.
#[cfg(test)]
pub(crate) fn tests_arith() -> Arith {
    Arith::new((1 << 61) - 1)
}

/// A prime and the values of all family parameters modulo that prime.
#[derive(Clone)]
pub struct SweepPoint {
    prime: u64,
    arith: Arith,
    values: Vec<Fe>,
    dimension: Fe,
    /// A number of everything that the fields depend on.
    kinematics: u64,
}

impl SweepPoint {
    /// `values` names every parameter of the family once, as canonical
    /// residues modulo `prime` (an odd prime below `2^63`).
    pub fn new(
        family: &IntegralFamily,
        prime: u64,
        values: &[(&str, u64)],
    ) -> Result<Self, SolverError> {
        if !(3..1 << 63).contains(&prime) || !Integer::from(prime).is_prime(0) {
            return Err(SolverError::InvalidInput(format!(
                "{prime} is not an odd prime below 2^63"
            )));
        }
        let arith = Arith::new(prime);
        let names = family.coefficient_context().parameter_names();
        let mut slots = vec![None; names.len()];
        for (name, value) in values {
            let index = names
                .iter()
                .position(|candidate| candidate == name)
                .ok_or_else(|| {
                    SolverError::InvalidInput(format!("unknown family parameter {name}"))
                })?;
            if *value >= prime {
                return Err(SolverError::InvalidInput(format!(
                    "the value of {name} is not a residue modulo {prime}"
                )));
            }
            if slots[index].replace(arith.from_u64(*value)).is_some() {
                return Err(SolverError::InvalidInput(format!(
                    "parameter {name} is given twice"
                )));
            }
        }
        let values = names
            .iter()
            .zip(slots)
            .map(|(name, slot)| {
                slot.ok_or_else(|| SolverError::InvalidInput(format!("no value for {name}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let zero = arith.zero();
        let mut point = Self {
            prime,
            arith,
            values,
            dimension: zero,
            kinematics: 0,
        };
        point.dimension = point.evaluate(family.dimension())?;
        point.kinematics = point.fingerprint(family)?;
        Ok(point)
    }

    /// A number of the family's denominators and invariants at the point: the
    /// fields and the rows of a sector depend on the point through them and
    /// the prime alone, the rows on the dimension as well.
    pub(crate) fn kinematics(&self) -> u64 {
        self.kinematics
    }

    fn fingerprint(&self, family: &IntegralFamily) -> Result<u64, SolverError> {
        let mut key = 0xCBF2_9CE4_8422_2325u64;
        let mut mix = |value: u64| {
            key = (key ^ value).wrapping_mul(0x0000_0100_0000_01B3);
            key ^= key >> 29;
        };
        mix(self.prime);
        mix(family.loop_count() as u64);
        mix(family.external_count() as u64);
        let coefficients = family
            .denominators()
            .iter()
            .flat_map(|denominator| {
                std::iter::once(denominator.constant()).chain(denominator.coefficients())
            })
            .chain(family.external_gram().iter().flatten())
            .chain(family.power_shifts());
        for coefficient in coefficients {
            mix(self.arith.to_u64(self.evaluate(coefficient)?));
        }
        Ok(key)
    }

    pub fn prime(&self) -> u64 {
        self.prime
    }

    pub(crate) fn arith(&self) -> &Arith {
        &self.arith
    }

    /// The value of the space-time dimension.
    pub(crate) fn dimension(&self) -> Fe {
        self.dimension
    }

    /// The value of a coefficient; an error when its denominator vanishes.
    pub(crate) fn evaluate(&self, coefficient: &Coefficient) -> Result<Fe, SolverError> {
        let field = &self.arith.field;
        let at = |polynomial: &crate::algebra::CoefficientPolynomial| {
            polynomial.evaluate_with_coeff_map(
                |value| value.to_finite_field(field),
                &self.values[..polynomial.nvars().min(self.values.len())],
                field,
            )
        };
        let denominator = at(&coefficient.denominator);
        let inverse = self.arith.inv(denominator).ok_or_else(|| {
            SolverError::InvalidInput(
                "a family coefficient has a vanishing denominator at the point".into(),
            )
        })?;
        Ok(self.arith.mul(at(&coefficient.numerator), inverse))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_sums_are_the_sums_of_the_products() {
        // The largest primes below 2^61, 2^62 and 2^63, and small ones.
        for prime in [
            3u64,
            65_537,
            (1 << 61) - 1,
            4_611_686_018_427_387_847,
            9_223_372_036_854_775_783,
        ] {
            let arith = Arith::new(prime);
            let mut state = 0x1234_5678_9ABC_DEF1u64;
            let mut next = || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            for length in [0usize, 1, 2, 3, 17, 1000] {
                let start = arith.from_u64(next());
                let mut sum = arith.deferred(start);
                let mut plain = start;
                // The largest residues too.
                let top = arith.from_u64(prime - 1);
                for index in 0..length {
                    let (a, b) = if index % 3 == 0 {
                        (top, top)
                    } else {
                        (arith.from_u64(next()), arith.from_u64(next()))
                    };
                    arith.defer(&mut sum, a, b);
                    plain = arith.add_mul(plain, a, b);
                }
                assert!(sum >> 64 < u128::from(prime));
                assert_eq!(arith.to_u64(arith.settle(sum)), arith.to_u64(plain));
                assert_eq!(raw(arith.settle(sum)), raw(plain));
            }
            // The largest stored residues.
            let largest = from_raw(prime - 1);
            let mut sum = 0;
            let mut plain = arith.zero();
            for _ in 0..100 {
                arith.defer(&mut sum, largest, largest);
                plain = arith.add_mul(plain, largest, largest);
            }
            assert_eq!(raw(arith.settle(sum)), raw(plain));
        }
    }
}
