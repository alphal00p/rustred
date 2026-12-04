//! Authenticated values over the exact indexed coefficient field.

use std::sync::Arc;

use symbolica::prelude::*;

use crate::algebra::{Coefficient, CoefficientPolynomial};

/// A canonical coefficient known to belong to one exact `K(n)` variable map.
///
/// Public constructors normalize numerator and denominator to coprime factors,
/// except checked native-result admission, which requires an already canonical
/// native rational function. That ingress authenticates context membership but
/// does not establish coprimality. The canonical invariant lets integral index
/// translations avoid a second polynomial GCD: `n -> n + a` is a polynomial-ring
/// automorphism and thus preserves coprimality.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IndexedCoefficient {
    pub(super) raw: Coefficient,
    pub(super) context: Arc<String>,
}

impl IndexedCoefficient {
    pub fn raw(&self) -> &Coefficient {
        &self.raw
    }

    pub fn is_zero(&self) -> bool {
        self.raw.is_zero()
    }

    pub fn to_expression(&self) -> Atom {
        self.raw.to_expression()
    }

    /// memlow1: the numerator and the denominator as indexed polynomials of
    /// this coefficient's context (no normalisation: they are coprime).
    pub(crate) fn split_sealed(&self) -> (IndexedPolynomial, IndexedPolynomial) {
        (
            IndexedPolynomial {
                raw: self.raw.numerator.clone(),
                context: Arc::clone(&self.context),
            },
            IndexedPolynomial {
                raw: self.raw.denominator.clone(),
                context: Arc::clone(&self.context),
            },
        )
    }

    /// memlow1: the coefficient whose parts [`Self::split_sealed`] gave (same
    /// context, coprime, normalised as they were).
    pub(crate) fn from_sealed_parts(numerator: &IndexedPolynomial, denominator: &IndexedPolynomial) -> Self {
        debug_assert_eq!(numerator.context, denominator.context);
        Self {
            raw: Coefficient {
                numerator: numerator.raw.clone(),
                denominator: denominator.raw.clone(),
            },
            context: Arc::clone(&numerator.context),
        }
    }
}

/// A polynomial over the exact index-extended map `K(n)`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IndexedPolynomial {
    pub(super) raw: CoefficientPolynomial,
    pub(super) context: Arc<String>,
}

impl IndexedPolynomial {
    pub fn raw(&self) -> &CoefficientPolynomial {
        &self.raw
    }

    pub fn to_expression(&self) -> Atom {
        self.raw.to_expression()
    }

    pub fn is_zero(&self) -> bool {
        self.raw.is_zero()
    }

    pub fn is_nonzero_constant(&self) -> bool {
        self.raw.is_constant() && !self.raw.is_zero()
    }
}
