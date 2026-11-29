//! Native rational coefficient arithmetic for a strictly recognized subset,
//! then an exact grouped rebuild of the generic polynomial for leaf-separable
//! coefficients ([`super::grouped`]). Other coefficients retain the original
//! Symbolica AtomField conversion.
use super::denominator::Translated;
use super::{Error, native};
use crate::scalar_numerator::service::PreparedScalarProducts;
use symbolica::{
    atom::{Atom, AtomCore},
    domains::atom::AtomField,
    poly::polynomial::MultivariatePolynomial,
    prelude::Q,
};

#[path = "exact.rs"]
mod exact;

#[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
#[path = "rejection.rs"]
pub(in crate::scalar_numerator) mod rejection;

#[derive(Debug)]
pub(super) struct Collected {
    pub polynomial: MultivariatePolynomial<AtomField, u32>,
    pub canonical_coefficients: bool,
}

pub(super) fn collect(
    prepared: &PreparedScalarProducts,
    translated: &Translated,
    mass: &Atom,
) -> Result<Collected, Error> {
    #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
    let force_generic = testing::FORCE_GENERIC.with(std::cell::Cell::get);
    #[cfg(not(any(test, feature = "weighted-lowering-diagnostics")))]
    let force_generic = false;
    if translated.real_rational_coefficients && !force_generic {
        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
        testing::RATIONAL_CALLS.with(|calls| calls.set(calls.get() + 1));
        let polynomial: MultivariatePolynomial<_, u32> =
            native("rational denominator polynomial conversion", || {
                translated
                    .atom
                    .try_to_polynomial(&Q, prepared.scalar_product_variables.clone())
            })?
            .map_err(|error| Error::NonPolynomialScalarProducts {
                detail: format!(
                    "recognized rational denominator polynomial was not convertible: {error}"
                ),
            })?;
        // Symbolica may auto-promote unknown expressions to new variables.
        // Never let that feature turn an opaque spectator into an integral axis.
        if polynomial.variables().as_ref() != prepared.scalar_product_variables.as_ref() {
            return Err(Error::NonPolynomialScalarProducts {
                detail: "rational denominator conversion changed the admitted coordinate map"
                    .into(),
            });
        }
        let polynomial = native("rational denominator coefficient conversion", || {
            polynomial.map_coeff(
                |coefficient| Atom::num(coefficient.clone()),
                AtomField::new(),
            )
        })?;
        return Ok(Collected {
            polynomial,
            canonical_coefficients: false,
        });
    }
    if !force_generic
        && let Some(polynomial) = native("grouped denominator polynomial conversion", || {
            super::grouped::collect(prepared, &translated.atom, mass)
        })?
    {
        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
        testing::GROUPED_CALLS.with(|calls| calls.set(calls.get() + 1));
        return Ok(Collected {
            polynomial,
            canonical_coefficients: false,
        });
    }
    if !force_generic
        && let Some(polynomial) = native("exact denominator coefficient conversion", || {
            exact::collect(prepared, &translated.atom)
        })?
    {
        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
        testing::EXACT_CALLS.with(|calls| calls.set(calls.get() + 1));
        return Ok(Collected {
            polynomial,
            canonical_coefficients: true,
        });
    }
    if !force_generic
        && let Some(polynomial) = native("formal denominator coefficient conversion", || {
            exact::collect_opaque(prepared, &translated.atom)
        })?
    {
        #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
        testing::OPAQUE_CALLS.with(|calls| calls.set(calls.get() + 1));
        return Ok(Collected {
            polynomial,
            canonical_coefficients: false,
        });
    }
    #[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
    testing::GENERIC_CALLS.with(|calls| calls.set(calls.get() + 1));
    // Only literal zeros are dropped here: the statistical zero test of the
    // default expression field samples every coefficient product in finite
    // fields, which dominated five-loop vacuum lowering. A coefficient that is
    // zero but not literally so only keeps a term with a vanishing weight.
    // The forced-generic reference (tests and diagnostics only) keeps the
    // statistical zero test: as the exact reference of the optimized lanes it
    // must cancel exact symbolic zeros before checked integral keying, like
    // they do. Production (`force_generic` is constant false there) is unchanged.
    let field = AtomField {
        statistical_zero_test: force_generic,
        ..AtomField::new()
    };
    let polynomial = native("whole denominator polynomial conversion", || {
        translated.atom.to_polynomial_in_vars_with_field::<u32>(
            prepared.scalar_product_variables.clone(),
            &field,
        )
    })?;
    Ok(Collected {
        polynomial,
        canonical_coefficients: false,
    })
}

#[cfg(any(test, feature = "weighted-lowering-diagnostics"))]
pub(in crate::scalar_numerator) mod testing {
    use std::cell::Cell;
    thread_local! {
        pub(super) static FORCE_GENERIC:Cell<bool>=const {Cell::new(false)};
        pub(super) static RATIONAL_CALLS:Cell<usize>=const {Cell::new(0)};
        pub(super) static GENERIC_CALLS:Cell<usize>=const {Cell::new(0)};
        pub(super) static GROUPED_CALLS:Cell<usize>=const {Cell::new(0)};
        pub(super) static EXACT_CALLS:Cell<usize>=const {Cell::new(0)};
        pub(super) static OPAQUE_CALLS:Cell<usize>=const {Cell::new(0)};
        static ACTIVE:Cell<bool>=const {Cell::new(false)};
    }
    /// Separate count keeps the existing observed tuple and Counts API stable.
    pub fn opaque_calls() -> usize {
        OPAQUE_CALLS.with(Cell::get)
    }
    /// Calls of the (rational, generic, grouped, exact) lanes in the active scope.
    pub fn current() -> Option<(usize, usize, usize, usize)> {
        ACTIVE.with(Cell::get).then(|| {
            (
                RATIONAL_CALLS.with(Cell::get),
                GENERIC_CALLS.with(Cell::get),
                GROUPED_CALLS.with(Cell::get),
                EXACT_CALLS.with(Cell::get),
            )
        })
    }
    /// Run with the given policy (`force_generic` disables optimized lanes)
    /// and return the (rational, generic, grouped, exact) lane calls.
    pub fn observed<T>(
        force_generic: bool,
        run: impl FnOnce() -> T,
    ) -> (T, usize, usize, usize, usize) {
        struct Restore(bool, usize, usize, usize, usize, usize);
        impl Drop for Restore {
            fn drop(&mut self) {
                FORCE_GENERIC.with(|flag| flag.set(self.0));
                RATIONAL_CALLS.with(|calls| calls.set(self.1));
                GENERIC_CALLS.with(|calls| calls.set(self.2));
                GROUPED_CALLS.with(|calls| calls.set(self.3));
                EXACT_CALLS.with(|calls| calls.set(self.4));
                OPAQUE_CALLS.with(|calls| calls.set(self.5));
                ACTIVE.with(|active| active.set(false));
            }
        }
        ACTIVE.with(|active| {
            assert!(
                !active.replace(true),
                "nested lowering diagnostic scopes are unsupported"
            )
        });
        let _rejections = super::rejection::Scope::new();
        let old = Restore(
            FORCE_GENERIC.with(|flag| flag.replace(force_generic)),
            RATIONAL_CALLS.with(|calls| calls.replace(0)),
            GENERIC_CALLS.with(|calls| calls.replace(0)),
            GROUPED_CALLS.with(|calls| calls.replace(0)),
            EXACT_CALLS.with(|calls| calls.replace(0)),
            OPAQUE_CALLS.with(|calls| calls.replace(0)),
        );
        let output = run();
        let counts = (
            RATIONAL_CALLS.with(Cell::get),
            GENERIC_CALLS.with(Cell::get),
            GROUPED_CALLS.with(Cell::get),
            EXACT_CALLS.with(Cell::get),
        );
        drop(old);
        (output, counts.0, counts.1, counts.2, counts.3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use symbolica::{
        atom::{NamespacedSymbol, SymbolBuilder},
        poly::PolyVariable,
    };

    #[test]
    fn rational_polynomial_conversion_refuses_an_auto_added_coordinate() {
        let symbol = |name: &str| {
            SymbolBuilder::new(
                NamespacedSymbol::try_parse(format!("rational_weighted_map_guard::{name}"))
                    .unwrap(),
            )
            .build()
            .unwrap()
        };
        let x = symbol("x");
        let y = symbol("y");
        let prepared = PreparedScalarProducts {
            dot_head: symbol("dot"),
            loop_momenta: Vec::new(),
            external_momenta: Vec::new(),
            scalar_products: vec![Atom::var(x)],
            scalar_product_variables: Arc::new(vec![PolyVariable::Symbol(x)]),
            limits: Default::default(),
        };
        // Deliberately corrupt the recognizer's bit to exercise the independent
        // post-conversion map guard. Normal syntax recognition declines y.
        let translated = Translated {
            atom: Atom::var(x) + Atom::var(y),
            real_rational_coefficients: true,
        };
        let error = collect(&prepared, &translated, &Atom::one()).unwrap_err();
        assert!(matches!(error, Error::NonPolynomialScalarProducts { .. }));
        assert!(error.to_string().contains("coordinate map"));
    }
}
