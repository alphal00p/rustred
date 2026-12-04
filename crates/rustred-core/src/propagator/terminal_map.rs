//! Extra residual terminals and their map onto the ORIGINAL terminals
//! (owner1, r5; lane toporder1's "V2": a rank-1 key of a top table declared a
//! residual of its Custom owner makes every rank-1 walk of that top cheap).
//!
//! A package may declare residual terminals beyond its original terminal set:
//! the owner's payload lists the key as one more residual (the engine tests an
//! owner's residuals before its rules, so the key is no longer stepped) and
//! `library.json` appends the terminal (ids `original_terminals..`, no
//! existing id moves). Such a package must ship `terminal-map.json`: for every
//! extra terminal, the stored row of its key on the ORIGINAL terminals only.
//! [`crate::propagator::library::PLibrary`] applies the map to every engine
//! output before the output's terminals are named (`reduce`,
//! `reduce_channels`; a t-adic request that reaches an extra terminal is
//! refused), so no result, row or store line names an extra terminal: results
//! stay on the original terminal set and stored rows stay valid across
//! revisions. A library with a map appends `,P_TERMINAL_MAP_VERSION=<v>` to
//! its identity (before the package revision); a library without one keeps its
//! identity byte for byte. An engine without this module refuses such a
//! package (`library.json` lists the file, an unknown field to it).
//!
//! Format (frozen; schema [`P_TERMINAL_MAP_SCHEMA`], version
//! [`P_TERMINAL_MAP_VERSION`]), JSON:
//!
//! ```text
//! { "schema": "rustred.p-terminal-map.v1",
//!   "version": 1,
//!   "digest": "<blake3 hex of the compact JSON of this record with digest \"\">",
//!   "original_terminals": 232,              // ids 0..232 are the original terminals
//!   "entries": [                            // one per extra terminal, ids 232.. in order
//!     { "terminal": { "id": 232, "node": "T241", "key": [1, .., -1, 0, 0] },
//!       "dimension": 5,                     // loops of the owner's presentation
//!       "provenance": "<free text: how the row was obtained>",
//!       "terms": [ { "basis": "unit", "tag": [[-6, -1], ..], "coefficient": "(..)/(..)" },
//!                  { "basis": { "residual": { "id": 133, "node": "T241", "key": [..] } },
//!                    "tag": [], "coefficient": ".." } ] } ] }
//! ```
//!
//! The `terms` of an entry are the row of the extra terminal's key in the
//! convention of `PLibrary::reduce(.., onto_masters = true)` (the rows of a
//! `rustred.p-terminal-masters.v1` file, copied as they are): with
//! `scheme_L = Gamma(1)^-L Gamma(-1)^-2L Gamma(-2)^L` (the convention-C3 tag)
//! and `N_L = (d-3)^L`, an extra terminal `x` satisfies
//! `N_L scheme_L T_x = Sum_j c_j tag_j T_j`, so a raw engine term
//! `(x, tag, c)` becomes `Sum_j (j, tag + tag_j - scheme_L, c c_j / N_L)`.
//! The digest is that of the record re-serialised compactly in field order
//! (`serde_json::to_vec`), with an empty `digest`, as the sweep-data files
//! seal themselves.
//!
//! Checks at load ([`PTerminalMap::from_json`], then
//! [`PTerminalMap::check_library`]; every failure is
//! [`PError::MalformedLibrary`] or [`PError::VersionMismatch`], fail closed):
//! schema and version; the digest; unknown fields; coefficients in the
//! library's parameters; tags within range; every library terminal with an id
//! `>= original_terminals` has exactly one entry and every entry names such a
//! terminal (a residual of the library with that node and key); every term
//! names `Unit` or an ORIGINAL residual with its node and key; `dimension` is
//! the loop count of the owner's presentation; and `original_terminals` is
//! BOUND by the library itself: each owner's original residual terminals
//! (ids below `original_terminals`) form ONE contiguous block of ids, as the
//! package writer assigns them (every owner of the published r2 / r3c1 / r4c1
//! packages), and its extra terminals come after the whole original set. A map
//! that calls an appended terminal original (e.g. `original_terminals` 233 with
//! one entry where 232 is appended too) splits that owner's block and is
//! refused. A later revision that appends terminals to an owner keeps this
//! rule: original ids stay where they are, appended ids go after the original
//! set, and the map lists every appended id.
//!
//! Names: a term or entry names a residual by id, node and key; the id and key
//! decide, and the node may be spelled either as the family name of the owner's
//! presentation or, for a BOXED owner, as its box's node (the name results
//! carry): both spellings are accepted ([`names_terminal`]). The family name is
//! read from the library's records; a payload is read only to learn a box's
//! node when the family spelling does not match.
//!
//! Test-only control ([`TERMINAL_MAP_CONTROL_ENV`]`=off` read when the library
//! is built, or [`PLibrary::set_terminal_map_control`]): the extra terminals
//! stay in the results. The library's identity then gains
//! `,P_TERMINAL_MAP_CONTROL=off` (after the revision), so a row, store, cache
//! or index written under control never carries the production identity; the
//! loader checks the package's identity without it. Never in production.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::algebra::{Coefficient, CoefficientContext, ExactAlgebraLimits};

use super::PTerminalId;
use super::basis::parse_coefficient;
use super::error::PError;
use super::library::{PLibrary, PTerminal};
use super::tag::GammaTag;

/// Schema of a terminal map file.
pub const P_TERMINAL_MAP_SCHEMA: &str = "rustred.p-terminal-map.v1";
/// Version of the terminal map format and of how it is applied. Not a
/// `p_versions()` entry: only a library that ships a map appends
/// `,P_TERMINAL_MAP_VERSION=<v>` to its identity.
pub const P_TERMINAL_MAP_VERSION: u32 = 1;
/// The identity key of [`P_TERMINAL_MAP_VERSION`].
pub const P_TERMINAL_MAP_VERSION_KEY: &str = "P_TERMINAL_MAP_VERSION";
/// The test-only switch (`off`: the map is not applied), read when a library
/// with a map is built.
pub const TERMINAL_MAP_CONTROL_ENV: &str = "RUSTRED_P_TERMINAL_MAP_CONTROL";
/// The identity suffix of a library whose map is switched off (test-only).
pub const P_TERMINAL_MAP_CONTROL_SUFFIX: &str = ",P_TERMINAL_MAP_CONTROL=off";

/// The file record (field order = serialisation order = digest order).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PTerminalMapFile {
    pub schema: String,
    pub version: u32,
    pub digest: String,
    pub original_terminals: u32,
    pub entries: Vec<PTerminalMapEntry>,
}

/// One extra terminal and its row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PTerminalMapEntry {
    pub terminal: PTerminalName,
    pub dimension: u8,
    pub provenance: String,
    pub terms: Vec<PTerminalMapTerm>,
}

/// A residual terminal as rows name it: id, node, key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PTerminalName {
    pub id: u32,
    pub node: String,
    pub key: Vec<i64>,
}

/// One term of a row (as in `rustred.p-terminal-masters.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PTerminalMapTerm {
    pub basis: PTerminalMapBasis,
    pub tag: Vec<(i8, i16)>,
    pub coefficient: String,
}

/// `"unit"` or `{"residual": {"id", "node", "key"}}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PTerminalMapBasis {
    #[serde(rename = "unit")]
    Unit,
    #[serde(rename = "residual")]
    Residual(PTerminalName),
}

impl PTerminalMapFile {
    /// The digest of the content: the compact JSON with an empty `digest`.
    pub fn content_digest(&self) -> Result<String, PError> {
        let mut copy = self.clone();
        copy.digest.clear();
        let bytes = serde_json::to_vec(&copy)
            .map_err(|error| malformed(format!("terminal map: {error}")))?;
        Ok(blake3::hash(&bytes).to_hex().to_string())
    }

    /// The record with its digest set.
    pub fn seal(mut self) -> Result<Self, PError> {
        self.digest = self.content_digest()?;
        Ok(self)
    }
}

/// A loaded terminal map: per extra terminal, its row in the raw engine
/// convention `(original terminal, tag shift, coefficient)` (see the module
/// documentation).
#[derive(Clone, Debug)]
pub struct PTerminalMap {
    file: PTerminalMapFile,
    rows: BTreeMap<PTerminalId, Vec<(PTerminalId, GammaTag, Coefficient)>>,
}

fn malformed(detail: impl Into<String>) -> PError {
    PError::MalformedLibrary(detail.into())
}

/// The convention-C3 tag of `loops` loops: `Gamma(1)^-L Gamma(-1)^-2L Gamma(-2)^L`.
pub(crate) fn scheme_tag(loops: u8) -> Result<GammaTag, PError> {
    let l = i16::from(loops);
    GammaTag::from_pairs([(1, -l), (-1, -2 * l), (-2, l)])
}

impl PTerminalMap {
    /// Parse and check a map file against itself (schema, version, digest,
    /// unknown fields, coefficients, tags, ids); the library checks follow in
    /// [`Self::check_library`].
    pub fn from_json(text: &str, context: &CoefficientContext) -> Result<Self, PError> {
        let file: PTerminalMapFile = serde_json::from_str(text)
            .map_err(|error| malformed(format!("terminal map: not a {P_TERMINAL_MAP_SCHEMA} record: {error}")))?;
        if file.schema != P_TERMINAL_MAP_SCHEMA || file.version != P_TERMINAL_MAP_VERSION {
            return Err(PError::VersionMismatch {
                name: "terminal map".to_owned(),
                expected: format!("{P_TERMINAL_MAP_SCHEMA} version {P_TERMINAL_MAP_VERSION}"),
                found: format!("{} version {}", file.schema, file.version),
            });
        }
        let digest = file.content_digest()?;
        if digest != file.digest {
            return Err(malformed(format!(
                "terminal map: the digest {:?} is not that of the content ({digest})",
                file.digest
            )));
        }
        if file.entries.is_empty() {
            return Err(malformed("terminal map without entries"));
        }
        let limits = ExactAlgebraLimits::default();
        let algebra = |error| malformed(format!("terminal map: {error}"));
        let d = context
            .parameter("d")
            .ok_or_else(|| malformed("terminal map: the library has no parameter d"))?;
        let mut rows = BTreeMap::new();
        for (index, entry) in file.entries.iter().enumerate() {
            let id = entry.terminal.id;
            let expected = file.original_terminals.checked_add(index as u32);
            if Some(id) != expected {
                return Err(malformed(format!(
                    "terminal map entry {index} names terminal {id}, expected {} (entries in id order from original_terminals {})",
                    expected.map_or_else(|| "?".to_owned(), |e| e.to_string()),
                    file.original_terminals
                )));
            }
            if entry.terms.is_empty() {
                return Err(malformed(format!("terminal map entry {id}: a row without terms")));
            }
            let scheme = scheme_tag(entry.dimension)?;
            let d_minus_3 = context
                .try_sub(&d, &context.integer(3), limits)
                .map_err(|error| algebra(error.to_string()))?;
            let mut norm = context.one();
            for _ in 0..entry.dimension {
                norm = context
                    .try_mul(&norm, &d_minus_3, limits)
                    .map_err(|error| algebra(error.to_string()))?;
            }
            let mut row = Vec::with_capacity(entry.terms.len());
            for term in &entry.terms {
                let target = match &term.basis {
                    PTerminalMapBasis::Unit => PTerminalId(0),
                    PTerminalMapBasis::Residual(name) => {
                        if name.id == 0 || name.id >= file.original_terminals {
                            return Err(malformed(format!(
                                "terminal map entry {id}: a term on terminal {}, not an original residual (ids 1..{})",
                                name.id, file.original_terminals
                            )));
                        }
                        PTerminalId(name.id)
                    }
                };
                let tag = GammaTag::from_pairs(term.tag.iter().copied())?;
                let shift = tag.add(&scheme.neg());
                shift.encode_dense(&mut Vec::new())?;
                let coefficient = parse_coefficient(context, &term.coefficient, limits)?;
                let coefficient = context
                    .try_div(&coefficient, &norm, limits)
                    .map_err(|error| algebra(error.to_string()))?;
                row.push((target, shift, coefficient));
            }
            rows.insert(PTerminalId(id), row);
        }
        Ok(Self { file, rows })
    }

    /// The map against the built library: the extra terminals are exactly the
    /// library's terminals `original_terminals..`, each a residual with the
    /// entry's node and key and an owner presentation of `dimension` loops;
    /// every term names `Unit` or an original residual with its node and key.
    pub fn check_library(&self, library: &PLibrary) -> Result<(), PError> {
        let total = library.terminals().len();
        let original = self.file.original_terminals as usize;
        if original == 0 || original >= total {
            return Err(malformed(format!(
                "terminal map: original_terminals {original} but the library has {total} terminals (an extra terminal needs ids {original}..)"
            )));
        }
        if total - original != self.file.entries.len() {
            return Err(malformed(format!(
                "terminal map: {} entries for the {} terminals {original}..{total} beyond the original set",
                self.file.entries.len(),
                total - original
            )));
        }
        // original_terminals bound by the library: each owner's original
        // residual terminals are one contiguous block (module documentation).
        let mut by_owner = BTreeMap::new();
        for (id, terminal) in library.terminals().iter().enumerate() {
            if let PTerminal::Residual { owner, .. } = terminal {
                by_owner.entry(owner).or_insert_with(Vec::new).push(id as u32);
            }
        }
        check_original_blocks(by_owner.into_values(), self.file.original_terminals).map_err(malformed)?;
        let named = |name: &PTerminalName, what: &str| -> Result<(), PError> {
            let id = PTerminalId(name.id);
            if !matches!(library.terminals().get(name.id as usize), Some(PTerminal::Residual { .. })) {
                return Err(malformed(format!("terminal map: {what} {} is not a residual terminal", name.id)));
            }
            // From the library's records (the family name of the owner's
            // presentation): no payload is read. Only a name that differs (a
            // boxed owner may be named by its box's node) is checked through
            // the payload's provenance prefix; both spellings are accepted.
            let (family, key) = library
                .residual_family_and_key(id)
                .ok_or_else(|| malformed(format!("terminal map: {what} {} has no owner", name.id)))?;
            if names_terminal(name, family, key.powers(), None) {
                return Ok(());
            }
            let residual = library
                .residual_terminal(id)?
                .ok_or_else(|| malformed(format!("terminal map: {what} {} is unknown", name.id)))?;
            let boxed = residual.boxed.then_some(residual.node.as_str());
            if !names_terminal(name, family, key.powers(), boxed) {
                return Err(malformed(format!(
                    "terminal map: {what} {} is {} {:?} in the library, the map says {} {:?}",
                    name.id,
                    residual.node,
                    residual.key.powers(),
                    name.node,
                    name.key
                )));
            }
            Ok(())
        };
        for entry in &self.file.entries {
            named(&entry.terminal, "extra terminal")?;
            let loops = library
                .residual_loops(PTerminalId(entry.terminal.id))
                .ok_or_else(|| malformed(format!("terminal map: terminal {} has no owner presentation", entry.terminal.id)))?;
            if loops != entry.dimension {
                return Err(malformed(format!(
                    "terminal map entry {}: dimension {} but its owner's presentation has {loops} loops",
                    entry.terminal.id, entry.dimension
                )));
            }
            for term in &entry.terms {
                if let PTerminalMapBasis::Residual(name) = &term.basis {
                    named(name, "term")?;
                }
            }
        }
        Ok(())
    }

    /// The number of original terminals (ids below it).
    pub fn original_terminals(&self) -> u32 {
        self.file.original_terminals
    }

    /// The recorded (and checked) content digest.
    pub fn digest(&self) -> &str {
        &self.file.digest
    }

    /// The file record.
    pub fn file(&self) -> &PTerminalMapFile {
        &self.file
    }

    /// The raw-convention row of an extra terminal; `None` for any other id.
    pub(crate) fn row(&self, terminal: PTerminalId) -> Option<&[(PTerminalId, GammaTag, Coefficient)]> {
        self.rows.get(&terminal).map(Vec::as_slice)
    }
}

/// Whether `name` names the residual whose owner presentation's family is
/// `family`, whose key is `key` and, for a boxed owner, whose box's node is
/// `box_node`: the keys agree and the node is either spelling.
pub fn names_terminal(name: &PTerminalName, family: &str, key: &[i64], box_node: Option<&str>) -> bool {
    name.key.as_slice() == key && (name.node == family || box_node == Some(name.node.as_str()))
}

/// The binding of `original_terminals` (module documentation): in every
/// group (the residual terminal ids of one owner) the ids below `original`
/// form one contiguous block.
pub fn check_original_blocks(
    groups: impl IntoIterator<Item = Vec<u32>>,
    original: u32,
) -> Result<(), String> {
    for mut ids in groups {
        ids.sort_unstable();
        let originals: Vec<u32> = ids.iter().copied().filter(|&id| id < original).collect();
        if let (Some(&first), Some(&last)) = (originals.first(), originals.last())
            && (last - first) as usize + 1 != originals.len()
        {
            return Err(format!(
                "terminal map: the original terminals {originals:?} of one owner are not one contiguous block: \
                 a terminal appended to that owner lies below original_terminals {original}"
            ));
        }
    }
    Ok(())
}

/// Whether the environment asks for the test-only control
/// ([`TERMINAL_MAP_CONTROL_ENV`]`=off`); warns on stderr when it does.
pub(crate) fn control_off_from_env() -> bool {
    let off = matches!(
        std::env::var(TERMINAL_MAP_CONTROL_ENV).as_deref().map(str::trim),
        Ok("off")
    );
    if off {
        eprintln!(
            "rustred: {TERMINAL_MAP_CONTROL_ENV}=off: the terminal map is NOT applied; results name extra terminals \
             and the identity carries {P_TERMINAL_MAP_CONTROL_SUFFIX} (test-only control)"
        );
    }
    off
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> CoefficientContext {
        CoefficientContext::try_new(["d"]).expect("context {d}")
    }

    fn file() -> PTerminalMapFile {
        PTerminalMapFile {
            schema: P_TERMINAL_MAP_SCHEMA.to_owned(),
            version: P_TERMINAL_MAP_VERSION,
            digest: String::new(),
            original_terminals: 3,
            entries: vec![PTerminalMapEntry {
                terminal: PTerminalName { id: 3, node: "T1".to_owned(), key: vec![1, 1, -1] },
                dimension: 2,
                provenance: "test".to_owned(),
                terms: vec![
                    PTerminalMapTerm {
                        basis: PTerminalMapBasis::Unit,
                        tag: vec![(-1, 2)],
                        coefficient: "(d-4)".to_owned(),
                    },
                    PTerminalMapTerm {
                        basis: PTerminalMapBasis::Residual(PTerminalName {
                            id: 2,
                            node: "T1".to_owned(),
                            key: vec![1, 1, 0],
                        }),
                        tag: vec![(-2, 2), (-1, -4), (1, -2)],
                        coefficient: "(d-3)^2/(2*d-7)".to_owned(),
                    },
                ],
            }],
        }
    }

    #[test]
    fn sealed_map_parses_and_converts_to_the_raw_convention() {
        let context = context();
        let text = serde_json::to_string_pretty(&file().seal().unwrap()).unwrap();
        let map = PTerminalMap::from_json(&text, &context).unwrap();
        assert_eq!(map.original_terminals(), 3);
        let row = map.row(PTerminalId(3)).unwrap();
        assert_eq!(row.len(), 2);
        // Unit: tag (-1,2) - scheme_2 = (-1,2) - [(1,-2),(-1,-4),(-2,2)], coefficient (d-4)/(d-3)^2.
        assert_eq!(row[0].0, PTerminalId(0));
        assert_eq!(row[0].1, GammaTag::from_pairs([(1, 2), (-1, 6), (-2, -2)]).unwrap());
        let expected = parse_coefficient(&context, "(d-4)/(d-3)^2", ExactAlgebraLimits::default()).unwrap();
        assert_eq!(row[0].2, expected);
        // Residual with the scheme tag itself: shift one, coefficient 1/(2d-7).
        assert_eq!(row[1].0, PTerminalId(2));
        assert!(row[1].1.is_one());
        let expected = parse_coefficient(&context, "1/(2*d-7)", ExactAlgebraLimits::default()).unwrap();
        assert_eq!(row[1].2, expected);
        assert!(map.row(PTerminalId(2)).is_none());
    }

    #[test]
    fn a_changed_content_or_digest_is_refused() {
        let context = context();
        let sealed = file().seal().unwrap();
        let mut changed = sealed.clone();
        changed.entries[0].terms[0].coefficient = "(d-5)".to_owned();
        let error = PTerminalMap::from_json(&serde_json::to_string(&changed).unwrap(), &context).unwrap_err();
        assert!(error.to_string().contains("digest"), "{error}");
        let mut digest = sealed.clone();
        digest.digest = "0".repeat(64);
        assert!(PTerminalMap::from_json(&serde_json::to_string(&digest).unwrap(), &context).is_err());
    }

    #[test]
    fn original_terminals_are_bound_by_each_owners_block() {
        // r5: T241 [133, 134, +232], T269 [24, 25, +233], others contiguous.
        let groups = || vec![vec![24, 25, 233], vec![133, 134, 232], vec![1, 2, 3]];
        assert!(check_original_blocks(groups(), 232).is_ok());
        // A map calling 232 original (original_terminals 233, one entry): T241's block splits.
        let error = check_original_blocks(groups(), 233).unwrap_err();
        assert!(error.contains("[133, 134, 232]"), "{error}");
        // Unsorted ids are sorted first; a single original or none is a block.
        assert!(check_original_blocks(vec![vec![134, 232, 133], vec![7], vec![300]], 232).is_ok());
        assert!(check_original_blocks(vec![vec![10, 12]], 232).is_err());
    }

    #[test]
    fn a_boxed_owner_is_named_by_either_spelling() {
        let name = |node: &str| PTerminalName { id: 160, node: node.to_owned(), key: vec![1, 1, 0] };
        assert!(names_terminal(&name("T162e"), "T162e", &[1, 1, 0], None));
        assert!(!names_terminal(&name("T162"), "T162e", &[1, 1, 0], None));
        assert!(names_terminal(&name("T162"), "T162e", &[1, 1, 0], Some("T162")));
        assert!(names_terminal(&name("T162e"), "T162e", &[1, 1, 0], Some("T162")));
        assert!(!names_terminal(&name("T163"), "T162e", &[1, 1, 0], Some("T162")));
        assert!(!names_terminal(&name("T162"), "T162e", &[1, 1, 1], Some("T162")));
    }

    #[test]
    fn unknown_fields_versions_and_bad_ids_are_refused() {
        let context = context();
        let text = serde_json::to_string(&file().seal().unwrap()).unwrap();
        let unknown = text.replacen("\"version\":1,", "\"version\":1,\"extra\":0,", 1);
        assert!(PTerminalMap::from_json(&unknown, &context).is_err());
        let mut version = file();
        version.version = 2;
        assert!(matches!(
            PTerminalMap::from_json(&serde_json::to_string(&version.seal().unwrap()).unwrap(), &context),
            Err(PError::VersionMismatch { .. })
        ));
        // An entry that does not start at original_terminals.
        let mut id = file();
        id.entries[0].terminal.id = 4;
        assert!(PTerminalMap::from_json(&serde_json::to_string(&id.seal().unwrap()).unwrap(), &context).is_err());
        // A term on an extra (not original) terminal.
        let mut term = file();
        if let PTerminalMapBasis::Residual(name) = &mut term.entries[0].terms[1].basis {
            name.id = 3;
        }
        assert!(PTerminalMap::from_json(&serde_json::to_string(&term.seal().unwrap()).unwrap(), &context).is_err());
        // A coefficient outside the parameters.
        let mut symbol = file();
        symbol.entries[0].terms[0].coefficient = "(e-4)".to_owned();
        assert!(PTerminalMap::from_json(&serde_json::to_string(&symbol.seal().unwrap()).unwrap(), &context).is_err());
    }
}
