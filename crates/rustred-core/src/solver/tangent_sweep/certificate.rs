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

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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
    CertificateContext::new(family, point, options)?
        .check(point, fields, pairs)
        .map(|_| ())
}

/// The random points of a certificate and what depends on them alone. One
/// context serves all sectors of a sweep.
pub struct CertificateContext {
    geometry: Geometry,
    points: Vec<PointValues>,
    /// Monomial values per degree, at every point.
    monomials: Mutex<HashMap<usize, Arc<Vec<Vec<Fe>>>>>,
    dimension: Fe,
    prime: u64,
}

/// Everything at one random point.
struct PointValues {
    x: Vec<Fe>,
    inverse: Vec<Fe>,
    powers: Powers,
    /// `[denominator][component]`: the derivative form.
    forms: Vec<Vec<Fe>>,
}

/// Per field, at one point: the divergence of the field and `V(x_c)`.
struct FieldValues {
    diagonal: Fe,
    divergence: Fe,
    derivatives: Vec<Fe>,
}

impl CertificateContext {
    pub fn new(
        family: &IntegralFamily,
        point: &SweepPoint,
        options: &CertificateOptions,
    ) -> Result<Self, SolverError> {
        if options.points == 0 {
            return Err(SolverError::InvalidInput(
                "a certificate needs at least one point".into(),
            ));
        }
        let geometry = Geometry::new(family, point)?;
        let arith = point.arith();
        let slots = geometry.denominators();
        let components = geometry.components();
        let mut random = StdRng::seed_from_u64(options.seed);
        let points = (0..options.points)
            .map(|_| {
                // Random values of the denominators; the homogenising
                // coordinate is 1.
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
                Ok(PointValues {
                    x,
                    inverse,
                    powers,
                    forms,
                })
            })
            .collect::<Result<Vec<_>, SolverError>>()?;
        Ok(Self {
            geometry,
            points,
            monomials: Mutex::new(HashMap::new()),
            dimension: point.dimension(),
            prime: point.prime(),
        })
    }

    /// Number of random points.
    pub fn points(&self) -> usize {
        self.points.len()
    }

    /// The integrand of an integral at a random point: `prod_c x_c^(-I_c)`.
    pub(super) fn integrand(
        &self,
        point: &SweepPoint,
        index: usize,
        integral: &[i16],
    ) -> Result<Fe, SolverError> {
        let arith = point.arith();
        let mut value = arith.one();
        for (c, &power) in integral.iter().enumerate() {
            value = arith.mul(value, self.points[index].powers.get(c, -power)?);
        }
        Ok(value)
    }

    /// Values of the monomials of `degree` at all points.
    fn monomial_values(
        &self,
        point: &SweepPoint,
        degree: usize,
    ) -> Result<Arc<Vec<Vec<Fe>>>, SolverError> {
        let mut cache = self.monomials.lock().expect("monomial cache");
        if let Some(values) = cache.get(&degree) {
            return Ok(values.clone());
        }
        let arith = point.arith();
        let monomials = Monomials::new(self.geometry.coordinates(), degree)?;
        let values = Arc::new(
            self.points
                .iter()
                .map(|at| {
                    monomials
                        .list()
                        .iter()
                        .map(|exponents| {
                            let mut value = arith.one();
                            for (variable, &exponent) in exponents
                                .iter()
                                .enumerate()
                                .take(self.geometry.coordinates())
                            {
                                for _ in 0..exponent {
                                    value = arith.mul(value, at.x[variable]);
                                }
                            }
                            value
                        })
                        .collect()
                })
                .collect::<Vec<Vec<Fe>>>(),
        );
        cache.insert(degree, values.clone());
        Ok(values)
    }

    /// Check reductions of one sector. Per demand and point: the divergence
    /// `demand - masters - pushes`.
    pub(super) fn check(
        &self,
        point: &SweepPoint,
        fields: &TangentFields,
        pairs: &[(&[WeightedIntegral], &SectorReduction)],
    ) -> Result<Vec<Vec<Fe>>, SolverError> {
        let arith = point.arith();
        let slots = self.geometry.denominators();
        let components = self.geometry.components();
        if fields.denominators() != slots
            || fields.prime() != self.prime
            || point.prime() != self.prime
        {
            return Err(SolverError::InvalidInput(
                "the fields are of another family or another prime".into(),
            ));
        }
        let monomials = Monomials::new(self.geometry.coordinates(), fields.degree())?;
        let values = self.monomial_values(point, fields.degree())?;
        let mut divergences = vec![Vec::with_capacity(self.points.len()); pairs.len()];
        for (round, at) in self.points.iter().enumerate() {
            let monomial_values = &values[round];
            let evaluate = |field: usize| -> FieldValues {
                let mut diagonal = arith.zero();
                let mut divergence = arith.zero();
                let mut derivatives = vec![arith.zero(); slots];
                for &(column, value) in &fields.components[field] {
                    let (t, component) =
                        (column as usize / components, column as usize % components);
                    let weight = arith.mul(value, monomial_values[t]);
                    if self.geometry.is_diagonal(component) {
                        diagonal = arith.add(diagonal, weight);
                    }
                    for (variable, &exponent) in monomials.list()[t].iter().enumerate().take(slots)
                    {
                        if exponent == 0 {
                            continue;
                        }
                        // d/dx_u of the monomial times the derivative of x_u.
                        let factor = arith.mul(
                            arith.mul(weight, arith.from_u64(u64::from(exponent))),
                            at.inverse[variable],
                        );
                        divergence =
                            arith.add_mul(divergence, factor, at.forms[variable][component]);
                    }
                    for (c, entry) in derivatives.iter_mut().enumerate() {
                        *entry = arith.add_mul(*entry, weight, at.forms[c][component]);
                    }
                }
                FieldValues {
                    diagonal,
                    divergence,
                    derivatives,
                }
            };
            let mut field_values: Vec<Option<FieldValues>> = Vec::new();
            field_values.resize_with(fields.actions.len(), || None);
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
                    let mut sum = arith.add_mul(values.divergence, values.diagonal, self.dimension);
                    for (c, &derivative) in values.derivatives.iter().enumerate() {
                        // -(power) V(x_c) / x_c.
                        let power = -multiplier.seed[c];
                        if power == 0 {
                            continue;
                        }
                        let factor = arith.from_signed(power);
                        sum = arith.add_mul(sum, arith.mul(factor, at.inverse[c]), derivative);
                    }
                    let weight = arith.from_u64(multiplier.weight);
                    let value = arith.mul(
                        arith.mul(sum, self.integrand(point, round, &multiplier.seed)?),
                        weight,
                    );
                    total = arith.add(total, value);
                }
                // demand - masters - pushes.
                let sum_of = |terms: &[WeightedIntegral]| -> Result<Fe, SolverError> {
                    let mut sum = arith.zero();
                    for (powers, coefficient) in terms {
                        sum = arith.add_mul(
                            sum,
                            self.integrand(point, round, powers)?,
                            arith.from_u64(*coefficient),
                        );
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
                        self.points.len()
                    )));
                }
                divergences[pair].push(total);
            }
        }
        Ok(divergences)
    }
}
