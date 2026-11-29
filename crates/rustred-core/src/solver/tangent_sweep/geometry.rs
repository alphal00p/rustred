//! The derivatives of the denominators at one point.
//!
//! The coordinates are the family's denominators `x_0 .. x_{N-1}` and one
//! homogenising coordinate `x_N` whose value is 1 and whose derivative
//! vanishes. With it, every derivative contraction `v . d x_c / d k_i` is a
//! linear form, whatever the masses and invariants of the family are.

use crate::family::{ContractionMomentum, IntegralFamily};

use super::super::SolverError;
use super::monomials::MAX_VARIABLES;
use super::point::{Fe, SweepPoint};

/// Linear form in the coordinates: `(coordinate, value)`.
pub(crate) type LinearForm = Vec<(u32, Fe)>;

pub(crate) struct Geometry {
    denominators: usize,
    loops: usize,
    momenta: usize,
    /// `[coordinate][loop * momenta + momentum]`.
    table: Vec<Vec<LinearForm>>,
}

impl Geometry {
    pub(crate) fn new(family: &IntegralFamily, point: &SweepPoint) -> Result<Self, SolverError> {
        let denominators = family.denominator_count();
        let loops = family.loop_count();
        let momenta = loops + family.external_count();
        if denominators + 1 > MAX_VARIABLES {
            return Err(SolverError::InvalidInput(format!(
                "{denominators} denominators exceed the {} of the tangent sweep",
                MAX_VARIABLES - 1
            )));
        }
        if family.power_shifts().iter().any(|shift| !shift.is_zero()) {
            return Err(SolverError::InvalidInput(
                "tangent fields of families with analytic power shifts are not supported".into(),
            ));
        }
        let arith = point.arith();
        let mut table = Vec::with_capacity(denominators);
        for denominator in 0..denominators {
            let mut forms = Vec::with_capacity(loops * momenta);
            for differentiated in 0..loops {
                for momentum in 0..momenta {
                    let contraction = if momentum < loops {
                        ContractionMomentum::Loop(momentum)
                    } else {
                        ContractionMomentum::External(momentum - loops)
                    };
                    let expansion = family
                        .derivative_contraction(denominator, differentiated, contraction)
                        .map_err(|error| SolverError::InvalidInput(error.to_string()))?;
                    let mut form = LinearForm::new();
                    for (coordinate, coefficient) in expansion
                        .denominator_coefficients()
                        .iter()
                        .chain(std::iter::once(expansion.constant()))
                        .enumerate()
                    {
                        let value = point.evaluate(coefficient)?;
                        if !arith.is_zero(value) {
                            form.push((coordinate as u32, value));
                        }
                    }
                    forms.push(form);
                }
            }
            table.push(forms);
        }
        Ok(Self {
            denominators,
            loops,
            momenta,
            table,
        })
    }

    pub(crate) fn denominators(&self) -> usize {
        self.denominators
    }

    /// Coordinates: the denominators and the homogenising one.
    pub(crate) fn coordinates(&self) -> usize {
        self.denominators + 1
    }

    /// Components `(loop, momentum)` of a vector field.
    pub(crate) fn components(&self) -> usize {
        self.loops * self.momenta
    }

    /// Whether a component contributes `d` to the divergence (`v . d/dk_i`
    /// with `v = k_i`).
    pub(crate) fn is_diagonal(&self, component: usize) -> bool {
        component % self.momenta == component / self.momenta
    }

    /// `v . d x_c / d k_i` for the component `(i, v)`.
    pub(crate) fn derivative(&self, denominator: usize, component: usize) -> &LinearForm {
        &self.table[denominator][component]
    }
}
