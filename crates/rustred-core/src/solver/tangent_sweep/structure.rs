//! The learned structure of a sector: which relations, in which order, solve
//! which columns. It does not depend on the dimension or on the prime; a
//! replay ([`super::LearnedSector::replay`]) re-derives every number from it
//! and refuses any difference.
//!
//! # Files
//!
//! A file (format 2) is the bytes [`MAGIC`] and sections: a tag of four letters, a
//! byte that says whether a reader must understand the section, the length, the
//! content, a checksum. `HEAD`, `FLDS`, `LEVL` and `FREE` hold the structure; a
//! reader skips a section that it does not know and need not understand, keeps its
//! bytes, and refuses one that it must understand. The names that are reserved for
//! such notes are the `SECTION_*` constants.
//!
//! A record says what it depends on: the family (a number of its derivative table),
//! the sector and box, the content of the fields that it uses (a number per field,
//! made of the places of its coefficients: the order in which a generator makes the
//! fields does not matter), and the numbers of the rules that its positions refer to
//! ([`StructureRules`]). A change of one of these makes the records that depend on it
//! unusable, and no others; nothing else does. Files of format 1 are read as well.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::super::SolverError;

/// Version of a structure in memory and of its file; structures of version 1 are
/// read and replayed as well.
pub const SECTOR_STRUCTURE_VERSION: u32 = 2;

/// The first bytes of a file of format 2.
const MAGIC: [u8; 8] = *b"RRSTRUC\x02";

/// A section of notes: the tag.
pub type SectionTag = [u8; 4];

/// How the structure came about (a sweep with dotted or raised lines, null rows).
pub const SECTION_PROVENANCE: SectionTag = *b"PROV";
/// Columns, relations and seconds of the learn.
pub const SECTION_COST: SectionTag = *b"COST";
/// A count of the sector's masters from elsewhere (a hint, not a certificate).
pub const SECTION_COUNT: SectionTag = *b"COUN";
/// The sector of the same orbit that it stands for, and the map of the lines.
pub const SECTION_ORBIT: SectionTag = *b"ORBI";
/// What was certified with it.
pub const SECTION_CERTIFIED: SectionTag = *b"CERT";

const HEAD: SectionTag = *b"HEAD";
const FIELDS: SectionTag = *b"FLDS";
const LEVELS: SectionTag = *b"LEVL";
const FREE: SectionTag = *b"FREE";

/// The numbers of the rules that the positions in a record refer to. A rule that
/// changes gets another number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructureRules {
    /// Order of the numerator monomials of a degree.
    pub monomials: u32,
    /// Order of the seeds of a degree (today the order of their monomials).
    pub seeds: u32,
    /// Order of the columns: degree, dot state, monomial.
    pub columns: u32,
    /// Order of the dot states: total dots, then the powers.
    pub states: u32,
    /// Meaning of blocks, front rows and late relations in a replay.
    pub replay: u32,
    /// Places of the coefficients of a field.
    pub coefficients: u32,
}

impl StructureRules {
    /// The rules of this code.
    pub const PRESENT: Self = Self {
        monomials: 1,
        seeds: 1,
        columns: 1,
        states: 1,
        replay: 1,
        coefficients: 1,
    };
}

/// How the box of a record was chosen. All zero when the record does not say
/// (format 1, or a structure made outside a sweep).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxChoice {
    /// Rank margin of the rules for the sector's number of lines.
    pub rank_margin: u32,
    /// Dot margin of the rules for the sector's number of lines.
    pub dot_margin: u32,
    /// The rank that a fresh learn started from: the demanded degree plus the rank
    /// margin. The box is larger when it was enlarged.
    pub start: u32,
}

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
#[derive(Clone, Debug, PartialEq, Eq)]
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
    /// The family ([`super::SweepCache::family`]); 0 when the record does not say.
    pub family: u64,
    pub rules: StructureRules,
    /// The margins that the box was learned with and the rank its learn started from.
    pub chosen: BoxChoice,
    /// Content of the fields, in the order of the positions of this record; empty
    /// when the record does not say (the positions are then those of the generator).
    pub field_ids: Vec<u64>,
    /// Sections of the file that are not the structure itself, as they are.
    pub notes: BTreeMap<SectionTag, Vec<u8>>,
}

/// A file of format 1, and the structure proper of format 2 (its fields in this
/// order must not change).
#[derive(Serialize, Deserialize)]
struct Version1 {
    version: u32,
    slots: u32,
    lines: Vec<u32>,
    dotted: Vec<(u32, u32)>,
    states: Vec<[u8; super::boxes::MAX_DOTTED]>,
    rank: u32,
    field_degree: u32,
    field_sizes: Vec<u32>,
    levels: Vec<LevelRecord>,
    free: Vec<u32>,
    parameters: u32,
    late: u32,
}

#[derive(Serialize, Deserialize)]
struct Head {
    slots: u32,
    lines: Vec<u32>,
    dotted: Vec<(u32, u32)>,
    states: Vec<[u8; super::boxes::MAX_DOTTED]>,
    rank: u32,
    field_degree: u32,
    parameters: u32,
    late: u32,
    family: u64,
    rules: StructureRules,
    chosen: BoxChoice,
}

fn input(message: impl std::fmt::Display) -> SolverError {
    SolverError::InvalidInput(format!("structure file: {message}"))
}

fn encoded<T: Serialize>(value: &T) -> Result<Vec<u8>, SolverError> {
    bincode::serde::encode_to_vec(value, bincode::config::standard()).map_err(input)
}

/// Read a value; all bytes must be used.
fn decoded<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, SolverError> {
    let (value, used) =
        bincode::serde::decode_from_slice(bytes, bincode::config::standard()).map_err(input)?;
    if used != bytes.len() {
        return Err(input(format!("{used} of {} bytes", bytes.len())));
    }
    Ok(value)
}

fn checksum(bytes: &[u8]) -> [u8; 8] {
    let hash = blake3::hash(bytes);
    let mut sum = [0u8; 8];
    sum.copy_from_slice(&hash.as_bytes()[..8]);
    sum
}

/// Append a section.
fn put(out: &mut Vec<u8>, tag: SectionTag, must: bool, content: &[u8]) {
    out.extend_from_slice(&tag);
    out.push(u8::from(must));
    out.extend_from_slice(&(content.len() as u64).to_le_bytes());
    out.extend_from_slice(content);
    out.extend_from_slice(&checksum(content));
}

/// The next section and what follows it.
#[allow(clippy::type_complexity)]
fn take(bytes: &[u8]) -> Result<(SectionTag, bool, &[u8], &[u8]), SolverError> {
    let short = || input("cut off");
    let (head, rest) = bytes.split_at_checked(13).ok_or_else(short)?;
    let mut tag = [0u8; 4];
    tag.copy_from_slice(&head[..4]);
    let mut length = [0u8; 8];
    length.copy_from_slice(&head[5..]);
    let length = usize::try_from(u64::from_le_bytes(length)).map_err(input)?;
    let (content, rest) = rest.split_at_checked(length).ok_or_else(short)?;
    let (sum, rest) = rest.split_at_checked(8).ok_or_else(short)?;
    if sum != checksum(content) {
        return Err(input(format!(
            "the section {} is damaged",
            String::from_utf8_lossy(&tag)
        )));
    }
    Ok((tag, head[4] != 0, content, rest))
}

impl SectorStructure {
    /// Bytes of the structure (to a file).
    pub fn to_bytes(&self) -> Result<Vec<u8>, SolverError> {
        let mut out = MAGIC.to_vec();
        let head = Head {
            slots: self.slots,
            lines: self.lines.clone(),
            dotted: self.dotted.clone(),
            states: self.states.clone(),
            rank: self.rank,
            field_degree: self.field_degree,
            parameters: self.parameters,
            late: self.late,
            family: self.family,
            rules: self.rules,
            chosen: self.chosen,
        };
        put(&mut out, HEAD, true, &encoded(&head)?);
        let fields = (&self.field_sizes, &self.field_ids);
        put(&mut out, FIELDS, true, &encoded(&fields)?);
        put(&mut out, LEVELS, true, &encoded(&self.levels)?);
        put(&mut out, FREE, true, &encoded(&self.free)?);
        for (&tag, content) in &self.notes {
            put(&mut out, tag, false, content);
        }
        Ok(out)
    }

    /// Read a structure, of format 2 or 1; all bytes must be used.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SolverError> {
        let Some(mut rest) = bytes.strip_prefix(&MAGIC[..]) else {
            return Self::from_version_1(bytes);
        };
        let mut parts: BTreeMap<SectionTag, &[u8]> = BTreeMap::new();
        let mut notes = BTreeMap::new();
        while !rest.is_empty() {
            let (tag, must, content, after) = take(rest)?;
            rest = after;
            let known = [HEAD, FIELDS, LEVELS, FREE].contains(&tag);
            if must && !known {
                return Err(input(format!(
                    "the section {} is of a later version",
                    String::from_utf8_lossy(&tag)
                )));
            }
            let twice = match known {
                true => parts.insert(tag, content).is_some(),
                false => notes.insert(tag, content.to_vec()).is_some(),
            };
            if twice {
                return Err(input(format!(
                    "the section {} is there twice",
                    String::from_utf8_lossy(&tag)
                )));
            }
        }
        let part = |tag: SectionTag| {
            parts
                .get(&tag)
                .copied()
                .ok_or_else(|| input(format!("no section {}", String::from_utf8_lossy(&tag))))
        };
        let head: Head = decoded(part(HEAD)?)?;
        let (field_sizes, field_ids): (Vec<u32>, Vec<u64>) = decoded(part(FIELDS)?)?;
        if !field_ids.is_empty() && field_ids.len() != field_sizes.len() {
            return Err(input("as many sizes as fields are needed"));
        }
        Ok(Self {
            version: SECTOR_STRUCTURE_VERSION,
            slots: head.slots,
            lines: head.lines,
            dotted: head.dotted,
            states: head.states,
            rank: head.rank,
            field_degree: head.field_degree,
            field_sizes,
            levels: decoded(part(LEVELS)?)?,
            free: decoded(part(FREE)?)?,
            parameters: head.parameters,
            late: head.late,
            family: head.family,
            rules: head.rules,
            chosen: head.chosen,
            field_ids,
            notes,
        })
    }

    /// The rank that the learn of the box started from; `None` when the record does
    /// not say (format 1: such a box is used as before, as one learned for the
    /// demand).
    pub fn start_rank(&self) -> Option<u32> {
        (self.chosen.start > 0).then_some(self.chosen.start)
    }

    /// Whether the learn of the box started from a larger rank than `wanted`.
    pub(super) fn started_above(&self, wanted: usize) -> bool {
        self.start_rank()
            .is_some_and(|start| start as usize > wanted)
    }

    fn from_version_1(bytes: &[u8]) -> Result<Self, SolverError> {
        let old: Version1 = decoded(bytes)?;
        if old.version != 1 {
            return Err(input(format!(
                "version {}, expected 1 or {SECTOR_STRUCTURE_VERSION}",
                old.version
            )));
        }
        Ok(Self {
            version: 1,
            slots: old.slots,
            lines: old.lines,
            dotted: old.dotted,
            states: old.states,
            rank: old.rank,
            field_degree: old.field_degree,
            field_sizes: old.field_sizes,
            levels: old.levels,
            free: old.free,
            parameters: old.parameters,
            late: old.late,
            family: 0,
            rules: StructureRules::PRESENT,
            chosen: BoxChoice::default(),
            field_ids: Vec::new(),
            notes: BTreeMap::new(),
        })
    }

    /// The structure for fields of these contents: the positions are those of the
    /// generator. Fields of other contents, or rules of another number, are refused.
    pub(super) fn for_fields(&self, ids: &[u64]) -> Result<Self, SolverError> {
        if !(1..=SECTOR_STRUCTURE_VERSION).contains(&self.version) {
            return Err(ReplayRefusal::Mismatch.error(format!("version {}", self.version)));
        }
        if self.rules != StructureRules::PRESENT {
            return Err(ReplayRefusal::Mismatch.error(format!("rules {:?}", self.rules)));
        }
        if self.field_ids.is_empty() || self.field_ids == ids {
            return Ok(self.clone());
        }
        let place: BTreeMap<u64, u32> = ids.iter().copied().zip(0..).collect();
        let other = || ReplayRefusal::Mismatch.error("other fields");
        if place.len() != ids.len() || self.field_ids.len() != ids.len() {
            return Err(other());
        }
        let map = self
            .field_ids
            .iter()
            .map(|id| place.get(id).copied().ok_or_else(other))
            .collect::<Result<Vec<u32>, _>>()?;
        let at = |field: u32| map.get(field as usize).copied().ok_or_else(other);
        let mut structure = self.clone();
        structure.field_ids = ids.to_vec();
        structure.field_sizes = vec![0; ids.len()];
        for (&to, &size) in map.iter().zip(&self.field_sizes) {
            structure.field_sizes[to as usize] = size;
        }
        for level in &mut structure.levels {
            for block in &mut level.blocks {
                for field in &mut block.fields {
                    *field = at(*field)?;
                }
            }
            for row in &mut level.front {
                row.field = at(row.field)?;
            }
            for late in &mut level.late {
                late.field = at(late.field)?;
            }
        }
        Ok(structure)
    }
}

/// How an error of a refused replay begins.
pub(super) const REFUSED: &str = "replay refused";

/// Whether an error is that of a refused replay.
pub(super) fn is_refusal(error: &SolverError) -> bool {
    matches!(error, SolverError::Certification(message) if message.starts_with(REFUSED))
}

/// Why a replay was refused; the kinds match the checks described in
/// `docs/tangent_sweep.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayRefusal {
    /// The file is of another family or box, of other fields or rules.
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
        SolverError::Certification(format!("{REFUSED} ({kind}): {detail}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> SectorStructure {
        SectorStructure {
            version: SECTOR_STRUCTURE_VERSION,
            slots: 5,
            lines: vec![0, 1, 3],
            dotted: vec![(1, 2)],
            states: vec![[1, 1, 1, 1], [2, 1, 1, 1]],
            rank: 3,
            field_degree: 2,
            field_sizes: vec![4, 7, 9],
            levels: vec![LevelRecord {
                degree: 0,
                state: 1,
                blocks: vec![BlockRecord {
                    seed: 2,
                    fields: vec![2, 0],
                    solved: vec![5, 6],
                }],
                front: vec![FrontRecord { field: 1, seed: 3 }],
                free: vec![0],
                late: vec![LateRecord {
                    field: 2,
                    seed: 1,
                    pivot: 0,
                }],
            }],
            free: vec![0, 4],
            parameters: 2,
            late: 1,
            family: 0xABCD,
            rules: StructureRules::PRESENT,
            chosen: BoxChoice {
                rank_margin: 2,
                dot_margin: 1,
                start: 2,
            },
            field_ids: vec![11, 22, 33],
            notes: [(SECTION_PROVENANCE, b"dotted 3".to_vec())].into(),
        }
    }

    #[test]
    fn files_come_back_and_damage_is_seen() {
        let structure = example();
        let bytes = structure.to_bytes().unwrap();
        assert_eq!(SectorStructure::from_bytes(&bytes).unwrap(), structure);
        for position in [9, 20, bytes.len() / 2, bytes.len() - 1] {
            let mut other = bytes.clone();
            other[position] ^= 0x40;
            let read = SectorStructure::from_bytes(&other);
            assert!(read.is_err() || read.unwrap() != structure, "{position}");
        }
        assert!(SectorStructure::from_bytes(&bytes[..bytes.len() - 3]).is_err());
        assert!(SectorStructure::from_bytes(b"RRSTRUC\x03").is_err());
        assert!(SectorStructure::from_bytes(b"").is_err());
    }

    #[test]
    fn later_sections_are_skipped_or_refused() {
        let structure = example();
        let mut bytes = structure.to_bytes().unwrap();
        put(&mut bytes, *b"ZZZZ", false, b"notes of a later version");
        let read = SectorStructure::from_bytes(&bytes).unwrap();
        assert_eq!(read.notes[b"ZZZZ"], b"notes of a later version");
        assert_eq!(read.levels, structure.levels);
        // The notes are kept.
        let again = SectorStructure::from_bytes(&read.to_bytes().unwrap()).unwrap();
        assert_eq!(again, read);
        put(&mut bytes, *b"YYYY", true, b"");
        let refused = SectorStructure::from_bytes(&bytes).unwrap_err().to_string();
        assert!(refused.contains("YYYY"), "{refused}");
    }

    #[test]
    fn files_of_format_1_are_read() {
        let new = example();
        let old = Version1 {
            version: 1,
            slots: new.slots,
            lines: new.lines.clone(),
            dotted: new.dotted.clone(),
            states: new.states.clone(),
            rank: new.rank,
            field_degree: new.field_degree,
            field_sizes: new.field_sizes.clone(),
            levels: new.levels.clone(),
            free: new.free.clone(),
            parameters: new.parameters,
            late: new.late,
        };
        let read = SectorStructure::from_bytes(&encoded(&old).unwrap()).unwrap();
        assert_eq!((read.version, read.family), (1, 0));
        // It does not say where its learn started.
        assert_eq!(read.start_rank(), None);
        assert!(!read.started_above(0));
        assert_eq!((new.rank, new.start_rank()), (3, Some(2)));
        assert!(new.started_above(1) && !new.started_above(2));
        assert_eq!(read.levels, new.levels);
        assert!(read.field_ids.is_empty());
        // Positions as they are.
        assert_eq!(read.for_fields(&[7, 8, 9]).unwrap(), read);
        let other = Version1 { version: 3, ..old };
        assert!(SectorStructure::from_bytes(&encoded(&other).unwrap()).is_err());
    }

    #[test]
    fn fields_are_found_by_content() {
        let structure = example();
        assert_eq!(structure.for_fields(&[11, 22, 33]).unwrap(), structure);
        let other = structure.for_fields(&[33, 11, 22]).unwrap();
        assert_eq!(other.field_sizes, [9, 4, 7]);
        let level = &other.levels[0];
        assert_eq!(level.blocks[0].fields, [0, 1]);
        assert_eq!(level.front[0].field, 2);
        assert_eq!(level.late[0].field, 0);
        assert_eq!(level.free, structure.levels[0].free);
        for ids in [
            &[11, 22, 34][..],
            &[11, 22],
            &[11, 22, 33, 44],
            &[11, 11, 33],
        ] {
            assert!(
                is_refusal(&structure.for_fields(ids).unwrap_err()),
                "{ids:?}"
            );
        }
        let rules = StructureRules {
            replay: 2,
            ..StructureRules::PRESENT
        };
        let later = SectorStructure { rules, ..structure };
        assert!(is_refusal(&later.for_fields(&[11, 22, 33]).unwrap_err()));
    }
}
