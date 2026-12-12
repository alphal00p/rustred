//! Univariate rational reconstruction over prime fields, lifted to Q.
//!
//! Univariate rational functions are reconstructed from black-box probes
//! modulo word-size primes and lifted to Q. [`reconstruct_univariate`]
//! ([`engine`]) runs Symbolica's black-box reconstructor
//! (`RationalPolynomial::reconstructor`, `poly::reconstruction`) on a RustRed
//! [`BlackBox`], with RustRed's probe log, denominator hints and fresh-prime
//! verification around it. It replaced RustRed's own FireFly driver
//! (Newton/Thiele interpolation with early termination, known-shape fits,
//! CRT with a Wang/MQRR race), which was removed after an A/B comparison on
//! the same black boxes.
//!
//! The primitives below implement these pieces from the papers (no
//! third-party code):
//!
//! | Piece | Source |
//! |---|---|
//! | Known degrees after the first prime (fit of a known shape) | FireFly, arXiv:1904.00009 §2.3 |
//! | CRT, Wang's reconstruction raced with Monagan's MQRR, acceptance over two consecutive primes | FireFly §2.3, Alg. 1, 2, 4 |
//! | Termination check in a fresh prime | FireFly §2.3, Alg. 3 |
//! | Bunches of points per black-box call | FireFly 2, arXiv:2004.01463 §3.1 |
//! | Per-prime probe state for resumption | FireFly 2 §4 (`ff_save`) |
//!
//! Layout:
//! - [`poly`]: dense `Zp64` polynomials and the normalisation of a
//!   fraction (denominator's lowest nonzero coefficient one);
//! - [`known`]: [`Shape`] and [`fit_known_shape`];
//! - [`factors`]: linear factors with small rational roots;
//! - [`rational`]: [`RationalFunction`] over Q, Wang and MQRR;
//! - [`lift`]: [`Lift`] (CRT + race + acceptance), used by the exact
//!   tangent-field series;
//! - [`driver`]: the [`BlackBox`] contract, the options, reports and errors;
//! - [`engine`]: [`reconstruct_univariate`] on Symbolica's reconstructor;
//! - [`checkpoint`]: the resumable probe log, [`FileProbeLog`];
//! - [`series`]: truncated power series and their Pade approximants
//!   ([`pade`]), for the series of a tangent-field series sweep.

pub mod checkpoint;
pub mod driver;
pub mod engine;
pub mod factors;
pub mod known;
pub mod lift;
pub mod poly;
pub mod rational;
pub mod series;

/// A `Zp64` element.
pub type Zp = symbolica::domains::finite_field::FiniteFieldElement<u64>;

pub use checkpoint::FileProbeLog;
pub use driver::{
    BlackBox, PrimeBlackBox, PrimeReport, ProbeFailure, ProbeLog, ProbeResult, Reconstruction,
    ReconstructionError, ReconstructionReport, UnivariateOptions, VerificationReport,
    reconstruction_primes,
};
pub use engine::{DenominatorHint, check_primes, image_primes, reconstruct_univariate};
pub use known::{Shape, fit_known_shape};
pub use lift::{Lift, LiftStatus};
pub use rational::{RationalFunction, mqrr_reconstruction, rational_image, wang_reconstruction};
pub use series::{Pade, pade, series_quotient, taylor_shift, unique_pade};

#[cfg(test)]
mod audit_driver_tests;
#[cfg(test)]
mod audit_primitive_tests;
#[cfg(test)]
mod driver_tests;
#[cfg(test)]
mod primitive_tests;
