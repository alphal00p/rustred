//! The learned structure of a sector: which relations, in which order, solve
//! which columns. It does not depend on the dimension or on the prime; a
//! replay ([`super::LearnedSector::replay`]) re-derives every number from it
//! and refuses any difference.

use serde::{Deserialize, Serialize};

use super::super::SolverError;

/// Version of [`SectorStructure`] files; a replay refuses another one.
pub const SECTOR_STRUCTURE_VERSION: u32 = 1;

/// One peel block: the relations of one seed that solve columns alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockRecord {
    /// Position of the seed's monomial in its degree.
    pub seed: u32,
    /// Positions of the fields, in the order they were tried.
    pub fields: Vec<u32>,
    /// Columns of the box that the block solves.
    pub solved: Vec<u32>,
}

/// One row of the elimination front.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontRecord {
    pub field: u32,
    /// Position of the seed's monomial in its degree.
    pub seed: u32,
}

/// One relation between the parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LateRecord {
    pub field: u32,
    pub seed: u32,
    /// The column of the parameter it fixes.
    pub pivot: u32,
}

/// One level: a numerator degree and a dot state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LevelRecord {
    pub degree: u32,
    pub state: u32,
    pub blocks: Vec<BlockRecord>,
    pub front: Vec<FrontRecord>,
    /// Free columns of the level, sorted.
    pub free: Vec<u32>,
    pub late: Vec<LateRecord>,
}

/// The learned structure of one sector and box.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectorStructure {
    pub version: u32,
    /// Denominators of the family.
    pub slots: u32,
    pub lines: Vec<u32>,
    /// `(line, largest power)`.
    pub dotted: Vec<(u32, u32)>,
    /// Dot states of the box (powers of the dotted lines).
    pub states: Vec<[u8; super::boxes::MAX_DOTTED]>,
    pub rank: u32,
    /// Degree of the fields and the number of components of every field: they
    /// must be the fields of the learn.
    pub field_degree: u32,
    pub field_sizes: Vec<u32>,
    pub levels: Vec<LevelRecord>,
    /// Columns that stay free in the end, sorted.
    pub free: Vec<u32>,
    pub parameters: u32,
    pub late: u32,
}

impl SectorStructure {
    /// Bytes of the structure (to a file).
    pub fn to_bytes(&self) -> Result<Vec<u8>, SolverError> {
        bincode::serde::encode_to_vec(self, bincode::config::standard())
            .map_err(|error| SolverError::InvalidInput(format!("structure file: {error}")))
    }

    /// Read a structure; the version must be the present one and all bytes
    /// must be used.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SolverError> {
        let (structure, used): (Self, usize) =
            bincode::serde::decode_from_slice(bytes, bincode::config::standard())
                .map_err(|error| SolverError::InvalidInput(format!("structure file: {error}")))?;
        if structure.version != SECTOR_STRUCTURE_VERSION || used != bytes.len() {
            return Err(SolverError::InvalidInput(format!(
                "structure file: version {} (read {used} of {} bytes), expected version {SECTOR_STRUCTURE_VERSION}",
                structure.version,
                bytes.len()
            )));
        }
        Ok(structure)
    }
}

/// Why a replay was refused; the kinds match the checks described in
/// `docs/tangent_sweep.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayRefusal {
    /// The file is of another box or other fields.
    Mismatch,
    /// A recorded relation does not solve its columns at this point.
    Row,
    /// Free columns, parameters or late relations differ from the learn's.
    Free,
    /// A late relation has no parameter as its pivot, or its system is
    /// singular.
    Late,
    /// A random relation of the box or a late relation is violated.
    Relation,
}

impl ReplayRefusal {
    /// The error of a refused replay.
    pub(super) fn error(self, detail: impl std::fmt::Display) -> SolverError {
        let kind = match self {
            Self::Mismatch => "mismatch",
            Self::Row => "row",
            Self::Free => "free columns",
            Self::Late => "late relation",
            Self::Relation => "violated relation",
        };
        SolverError::Certification(format!("replay refused ({kind}): {detail}"))
    }
}
