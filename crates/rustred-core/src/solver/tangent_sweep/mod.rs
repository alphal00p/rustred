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
//!   on it;
//! - [`sweep`]: all sectors of a top sector, one value and one prime;
//! - [`TerminalBasis`]: a fixed set of independent terminals;
//! - [`SweepFunction`]: the coefficients on it as functions, for the
//!   reconstruction from many values;
//! - [`reduce_exact`]: exact coefficients, in one call or in pieces.

mod axpy;
mod basis;
mod boxes;
mod cache;
mod certificate;
mod exact;
mod fields;
mod flat;
mod geometry;
mod groups;
mod local;
mod monomials;
mod point;
mod points;
mod prefetch;
mod rows;
mod structure;
mod sweep;
mod threads;
mod value;

pub use basis::{Expressed, ExpressedSeries, TerminalBasis};
pub use boxes::{BOX_RULES_VERSION, BoxRules, SectorBox};
pub use cache::{SweepCache, SweepCacheOptions, SweepCacheStatistics};
pub use certificate::{CertificateContext, CertificateOptions, certify, certify_all};
pub use exact::{
    EXACT_PLAN_VERSION, ExactEstimate, ExactOptions, ExactOutcome, ExactPlan, ExactReduction,
    ExactReport, ExactRequest, ExactSeriesOptions, ExactSum, PointRange, PointReport,
    SeriesExactReport, SeriesFault, SeriesPrimeReport, TerminalChoice, compute_points,
    estimate_exact, finish_exact, plan_exact, reduce_exact,
};
pub use fields::{ProductQuotient, TANGENT_FIELDS_VERSION, TangentFields, TangentOptions};
pub use local::{
    LearnOptions, LearnReport, LearnSeconds, LearnedSector, Multiplier, SECTOR_SOLVE_VERSION,
    SectorReduction, WeightedIntegral,
};
pub use point::SweepPoint;
pub use structure::{
    BlockRecord, BoxChoice, FrontRecord, LateRecord, LevelRecord, ReplayRefusal, SECTION_CERTIFIED,
    SECTION_COST, SECTION_COUNT, SECTION_ORBIT, SECTION_PROVENANCE, SECTOR_STRUCTURE_VERSION,
    SectionTag, SectorStructure, StructureRules,
};
pub use sweep::{
    Demand, Elimination, NullRows, SWEEP_VERSION, SectorReport, SeriesOptions, SeriesReport,
    SeriesResume, SweepFault, SweepOptions, SweepResult, Terminals, sweep, sweep_points,
};
pub use value::{
    DemandAt, DemandSeriesAt, RelationOptions, SeriesValue, SeriesValueFault, SweepFunction,
    SweepFunctionAtPrime, SweepValue, ValueHook, relations, value, value_points,
};
