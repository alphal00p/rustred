//! RustRed's adapter to Symbolica's black-box rational function reconstruction.
//!
//! Symbolica 394f6e16d took a `ReconstructionOptions` value and a plain
//! `FnMut` oracle (`reconstruct_rational_function_over_q_fallible`).
//! Symbolica community (a0ac15b6 onwards) builds a [`Reconstructor`] and asks
//! for `Clone + Send` oracles, which it may call on several threads. The
//! semi-numerical routes keep their option windows (`source_weights` grows
//! them pass by pass) and their stateful single-thread oracles: [`reconstruct`]
//! maps the options onto the builder and shares the oracle behind a mutex. The
//! reconstructor runs on one core, so the lock is never contended.

use std::sync::{Arc, Mutex, PoisonError};

use symbolica::domains::finite_field::{FiniteFieldElement, Zp64};
use symbolica::domains::integer::Z;
use symbolica::poly::PolyVariable;
use symbolica::poly::reconstruction::{
    ReconstructionError, ReconstructionMethod, ReconstructionStats, Reconstructor,
};

use crate::algebra::Coefficient;

/// The settings RustRed chooses, with the defaults and the meaning of Symbolica
/// 394f6e16d's `ReconstructionOptions` (every other setting is Symbolica's default).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReconstructionOptions {
    /// Enforces `max_degree` as a cap and the probe, attempt and prime budgets.
    /// Without it (394f6e16d's ordinary mode) the budgets are ignored and work
    /// stops only for resources or correctness.
    pub diagnostics_enabled: bool,
    /// The starting bound of the adaptive degree search; with diagnostics also
    /// its cap.
    pub max_degree: u16,
    pub max_probes: usize,
    pub verification_points: usize,
    pub max_attempts: usize,
}

impl Default for ReconstructionOptions {
    fn default() -> Self {
        Self {
            diagnostics_enabled: false,
            max_degree: 128,
            max_probes: 1_000_000,
            verification_points: 3,
            max_attempts: 4,
        }
    }
}

#[cfg(test)]
impl ReconstructionOptions {
    pub fn with_diagnostics(mut self) -> Self {
        self.diagnostics_enabled = true;
        self
    }
}

/// The coefficient over Q whose images modulo the primes the oracle returns
/// (`Ok(None)`: no value at that point), and the statistics of the call.
pub(crate) fn reconstruct<E, F>(
    variables: Arc<Vec<PolyVariable>>,
    oracle: F,
    method: ReconstructionMethod,
    options: &ReconstructionOptions,
    max_primes: usize,
) -> Result<(Coefficient, ReconstructionStats), ReconstructionError<E>>
where
    E: Send,
    F: FnMut(&Zp64, &[FiniteFieldElement<u64>]) -> Result<Option<FiniteFieldElement<u64>>, E>
        + Send,
{
    let mut reconstructor = Reconstructor::<Coefficient>::new(&Z, variables)
        .method(method)
        .verification_points(options.verification_points);
    if options.diagnostics_enabled {
        reconstructor = reconstructor
            .max_degree(options.max_degree)
            .max_probes(options.max_probes)
            .max_attempts(options.max_attempts)
            .max_primes(max_primes);
    }
    // A zero degree is refused by Symbolica: as `max_degree` with diagnostics,
    // as `initial_degree_bound` without.
    if !options.diagnostics_enabled || options.max_degree > 0 {
        reconstructor = reconstructor.initial_degree_bound(options.max_degree);
    }
    let oracle = Mutex::new(oracle);
    let shared = |field: &Zp64, point: &[FiniteFieldElement<u64>]| {
        (oracle.lock().unwrap_or_else(PoisonError::into_inner))(field, point)
    };
    let coefficient = reconstructor.reconstruct(shared)?;
    Ok((coefficient, reconstructor.stats().clone()))
}
