//! Integrand-level certificate of a sector reduction.
//!
//! A reduction subtracts multiples of relations from a demand. Every relation
//! is a total divergence, so the difference of the demand, the local masters
//! and the pushes, as a function of the denominators, is a sum of divergences:
//! `demand - masters - pushes = sum weight * (divergence of field x seed)`.
//! This is an identity between rational functions of the denominators: it holds
//! at every point of the coordinates, and needs no integration.
//!
//! The check evaluates both sides at random points modulo the prime. The
//! divergence is computed from the components of the field, by the chain rule
//! on the derivative table, not from the row templates that the solver used: a
//! wrong row, a wrong sign in a field, a wrong shift or a lost push is seen. A
//! random wrong identity survives one point with probability about 1/p.
//!
//! What it does not check: that the terminals are independent, that the box
//! closes, the demand itself, and the zero-sector classification.

use rand::{Rng, SeedableRng, rngs::StdRng};

use crate::family::IntegralFamily;

use super::super::SolverError;
use super::fields::TangentFields;
use super::geometry::Geometry;
use super::local::{SectorReduction, WeightedIntegral};
use super::monomials::Monomials;
use super::point::{Fe, SweepPoint};

/// Options of [`certify`].
#[derive(Clone, Copy, Debug)]
pub struct CertificateOptions {
    /// Random points; each is one check with an error probability of about
    /// 1/p.
    pub points: usize,
    /// Random numbers of the points.
    pub seed: u64,
}

impl Default for CertificateOptions {
    fn default() -> Self {
        Self {
            points: 2,
            seed: 0x4345_5254,
        }
    }
}

/// Values at a random point: the coordinates and their powers.
struct Powers {
    /// `x_c^k` for `k` in `-31 ..= 31`, index `k + 31`.
    table: Vec<Vec<Fe>>,
}

impl Powers {
    /// `x_c^power`.
    fn get(&self, coordinate: usize, power: i16) -> Result<Fe, SolverError> {
        let index = usize::try_from(power + 31)
            .ok()
            .filter(|&index| index < 63)
            .ok_or_else(|| {
                SolverError::InvalidInput(format!("the power {power} is out of range"))
            })?;
        Ok(self.table[coordinate][index])
    }
}

/// Check the reduction of a demand against the integrand identity.
///
/// `fields` are the fields that were learned with, `reduction` must carry its
/// multipliers (`LearnedSector::reduce_with(.., true)`).
pub fn certify(
    family: &IntegralFamily,
    point: &SweepPoint,
    fields: &TangentFields,
    demand: &[WeightedIntegral],
    reduction: &SectorReduction,
    options: &CertificateOptions,
) -> Result<(), SolverError> {
    certify_all(family, point, fields, &[(demand, reduction)], options)
}

/// As [`certify`], for several demands of one sector; the values of the fields
/// at the points are shared.
pub fn certify_all(
    family: &IntegralFamily,
    point: &SweepPoint,
    fields: &TangentFields,
    pairs: &[(&[WeightedIntegral], &SectorReduction)],
    options: &CertificateOptions,
) -> Result<(), SolverError> {
    if options.points == 0 {
        return Err(SolverError::InvalidInput(
            "a certificate needs at least one point".into(),
        ));
    }
    let geometry = Geometry::new(family, point)?;
    let arith = point.arith();
    let slots = geometry.denominators();
    let coordinates = geometry.coordinates();
    let components = geometry.components();
    let monomials = Monomials::new(coordinates, fields.degree())?;
    if fields.denominators() != slots || fields.prime() != point.prime() {
        return Err(SolverError::InvalidInput(
            "the fields are of another family or another prime".into(),
        ));
    }
    let mut random = StdRng::seed_from_u64(options.seed);
    for round in 0..options.points {
        // Random values of the denominators; the homogenising coordinate is 1.
        let x: Vec<Fe> = (0..slots)
            .map(|_| {
                loop {
                    let value = arith.from_u64(random.random());
                    if !arith.is_zero(value) {
                        return value;
                    }
                }
            })
            .chain(std::iter::once(arith.one()))
            .collect();
        let inverse: Vec<Fe> = x
            .iter()
            .map(|&value| {
                arith
                    .inv(value)
                    .ok_or_else(|| SolverError::Certification("zero coordinate".into()))
            })
            .collect::<Result<_, _>>()?;
        let powers = Powers {
            table: (0..slots)
                .map(|c| {
                    let mut row = vec![arith.one(); 63];
                    for k in 1..=31 {
                        row[31 + k] = arith.mul(row[31 + k - 1], x[c]);
                        row[31 - k] = arith.mul(row[31 - k + 1], inverse[c]);
                    }
                    row
                })
                .collect(),
        };
        // The integrand of an integral: prod_c x_c^(-I_c).
        let integrand = |integral: &[i16]| -> Result<Fe, SolverError> {
            let mut value = arith.one();
            for (c, &power) in integral.iter().enumerate() {
                value = arith.mul(value, powers.get(c, -power)?);
            }
            Ok(value)
        };
        // Monomials of the components, and the linear forms of the
        // derivatives.
        let monomial_values: Vec<Fe> = monomials
            .list()
            .iter()
            .map(|exponents| {
                let mut value = arith.one();
                for (variable, &exponent) in exponents.iter().enumerate().take(coordinates) {
                    for _ in 0..exponent {
                        value = arith.mul(value, x[variable]);
                    }
                }
                value
            })
            .collect();
        let forms: Vec<Vec<Fe>> = (0..slots)
            .map(|denominator| {
                (0..components)
                    .map(|component| {
                        geometry.derivative(denominator, component).iter().fold(
                            arith.zero(),
                            |sum, &(coordinate, value)| {
                                arith.add_mul(sum, value, x[coordinate as usize])
                            },
                        )
                    })
                    .collect()
            })
            .collect();
        // Per field: the divergence without the seed, and `V(x_c)`.
        struct FieldValues {
            diagonal: Fe,
            divergence: Fe,
            derivatives: Vec<Fe>,
        }
        let mut field_values: Vec<Option<FieldValues>> = Vec::new();
        field_values.resize_with(fields.actions.len(), || None);
        let evaluate = |field: usize| -> FieldValues {
            let mut diagonal = arith.zero();
            let mut divergence = arith.zero();
            let mut derivatives = vec![arith.zero(); slots];
            for &(column, value) in &fields.components[field] {
                let (t, component) = (column as usize / components, column as usize % components);
                let monomial = monomial_values[t];
                let weight = arith.mul(value, monomial);
                if geometry.is_diagonal(component) {
                    diagonal = arith.add(diagonal, weight);
                }
                let exponents = &monomials.list()[t];
                for (variable, &exponent) in exponents.iter().enumerate().take(slots) {
                    if exponent == 0 {
                        continue;
                    }
                    // d/dx_u of the monomial times the derivative of x_u.
                    let factor = arith.mul(
                        arith.mul(weight, arith.from_u64(u64::from(exponent))),
                        inverse[variable],
                    );
                    divergence = arith.add_mul(divergence, factor, forms[variable][component]);
                }
                for (c, entry) in derivatives.iter_mut().enumerate() {
                    *entry = arith.add_mul(*entry, weight, forms[c][component]);
                }
            }
            FieldValues {
                diagonal,
                divergence,
                derivatives,
            }
        };
        for (pair, (demand, reduction)) in pairs.iter().enumerate() {
            let mut total = arith.zero();
            for multiplier in &reduction.multipliers {
                let field = multiplier.field as usize;
                if field >= field_values.len() || multiplier.seed.len() != slots {
                    return Err(SolverError::InvalidInput(
                        "a multiplier names another field or another family".into(),
                    ));
                }
                if field_values[field].is_none() {
                    field_values[field] = Some(evaluate(field));
                }
                let Some(values) = field_values[field].as_ref() else {
                    continue;
                };
                let mut sum = arith.add_mul(values.divergence, values.diagonal, point.dimension());
                for (c, &derivative) in values.derivatives.iter().enumerate() {
                    // -(power) V(x_c) / x_c.
                    let power = -multiplier.seed[c];
                    if power == 0 {
                        continue;
                    }
                    let factor = arith.from_signed(power);
                    sum = arith.add_mul(sum, arith.mul(factor, inverse[c]), derivative);
                }
                let weight = arith.from_u64(multiplier.weight);
                let value = arith.mul(arith.mul(sum, integrand(&multiplier.seed)?), weight);
                total = arith.add(total, value);
            }
            // demand - masters - pushes.
            let sum_of = |terms: &[WeightedIntegral]| -> Result<Fe, SolverError> {
                let mut sum = arith.zero();
                for (powers, coefficient) in terms {
                    sum = arith.add_mul(sum, integrand(powers)?, arith.from_u64(*coefficient));
                }
                Ok(sum)
            };
            let left = arith.sub(
                sum_of(demand)?,
                arith.add(sum_of(&reduction.masters)?, sum_of(&reduction.pushes)?),
            );
            if !arith.is_zero(arith.sub(left, total)) {
                return Err(SolverError::Certification(format!(
                    "the integrand identity of reduction {pair} fails at random point {round} of {}",
                    options.points
                )));
            }
        }
    }
    Ok(())
}
