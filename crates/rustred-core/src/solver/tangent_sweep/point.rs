//! One numeric point: a prime and a value of every family parameter.

use symbolica::domains::finite_field::{FiniteFieldCore, FiniteFieldElement, ToFiniteField, Zp64};
use symbolica::domains::{Ring, RingOps};
use symbolica::prelude::Integer;

use crate::algebra::Coefficient;
use crate::family::IntegralFamily;
use crate::reduction::ordered_reduction::modular::simd::{Coefficient as Factor, Kernel};

use super::super::SolverError;

/// An element of the prime field, in Symbolica's Montgomery form.
pub(crate) type Fe = FiniteFieldElement<u64>;

/// Arithmetic modulo one prime: Symbolica's `Zp64`, with the engine's vector
/// kernel for dense row updates.
#[derive(Clone)]
pub(crate) struct Arith {
    field: Zp64,
    kernel: Kernel,
}

impl Arith {
    fn new(prime: u64) -> Self {
        let field = Zp64::new(prime);
        Self {
            kernel: Kernel::new(&field),
            field,
        }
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

    /// The inverse of a nonzero element.
    pub(crate) fn inv(&self, a: Fe) -> Option<Fe> {
        Ring::try_inv(&self.field, &a)
    }

    /// `row[j] += factor * source[j]`.
    #[inline]
    pub(crate) fn axpy(&self, row: &mut [Fe], source: &[Fe], factor: Fe) {
        self.kernel
            .apply(&self.field, row, source, Factor::Constant(factor), false);
    }

    /// `row[j] *= factor`.
    pub(crate) fn scale(&self, row: &mut [Fe], factor: Fe) {
        for value in row {
            *value = self.mul(*value, factor);
        }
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

/// A prime and the values of all family parameters modulo that prime.
#[derive(Clone)]
pub struct SweepPoint {
    prime: u64,
    arith: Arith,
    values: Vec<Fe>,
    dimension: Fe,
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
        };
        point.dimension = point.evaluate(family.dimension())?;
        Ok(point)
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
