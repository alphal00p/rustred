//! Tangent-field sweep: reductions with relations that never raise a
//! denominator power.
//!
//! A sector is solved locally, on its box of integrals, with the
//! integration-by-parts relations of the vector fields that are tangent to
//! all of its lines ([`TangentFields`]). Terms with a pinched line are pushed
//! to the sectors below it. The modules of this step:
//!
//! - [`SweepPoint`]: the numeric point (prime and parameter values);
//! - the derivative table of the family in its own coordinates;
//! - [`TangentFields`]: the field generator of one sector and degree;
//! - [`BoxRules`] and [`SectorBox`]: the box of a sector and the margins that
//!   size it, as data;
//! - [`LearnedSector`]: the sector-local solve and the reduction of a demand
//!   on it.

mod boxes;
mod certificate;
mod fields;
mod geometry;
mod local;
mod monomials;
mod point;
mod rows;
mod structure;
mod sweep;

pub use boxes::{BOX_RULES_VERSION, BoxRules, SectorBox};
pub use certificate::{CertificateContext, CertificateOptions, certify, certify_all};
pub use fields::{ProductQuotient, TANGENT_FIELDS_VERSION, TangentFields, TangentOptions};
pub use local::{
    LearnOptions, LearnReport, LearnedSector, Multiplier, SECTOR_SOLVE_VERSION, SectorReduction,
    WeightedIntegral,
};
pub use point::SweepPoint;
pub use structure::{
    BlockRecord, FrontRecord, LateRecord, LevelRecord, ReplayRefusal, SECTOR_STRUCTURE_VERSION,
    SectorStructure,
};
pub use sweep::{
    Demand, Elimination, SWEEP_VERSION, SectorReport, SweepFault, SweepOptions, SweepResult,
    Terminals, sweep,
};
