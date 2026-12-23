//! Data of the tangent-field sweep that is worth keeping: shipped with a
//! library (read-only) or kept in a lasting local cache.
//!
//! A directory of sweep data (`rustred.p-sweep-data.v1`) is bound to one
//! library by its identity and holds, per family (a presentation's family
//! name), up to three kinds of files:
//!
//! ```text
//! INDEX.json                          rustred.p-sweep-data.v1: the library identity, the files and their digests
//! <family>/basis[.<n>].json           rustred.tangent-sweep-basis.v1: independent terminals, the exact relations
//!                                     that express the other terminals of a box through them, the box
//! <family>/masters[.<n>].json         rustred.p-terminal-masters.v1: what the library's tables give for every
//!                                     terminal alone (onto its masters), the expensive step of a reduction
//! <family>/results/<digest16>.json    rustred.tangent-sweep-report.v1: an exact reduction, as the command
//!                                     `rustred tangent-sweep` writes it, keyed by the digest of its demand
//! ```
//!
//! Every file carries a `digest`: for a basis and a masters file the blake3
//! hex of its JSON text with an empty `digest` (recomputed on reading), for a
//! result the digest of its demand ([`ExactRequest::digest`]). A result is
//! used only for a request whose own digest is its key, and only when its
//! statistics record every value as certified, unless the request accepts
//! uncertified results ([`super::sweep::PSweepOptions::accept_uncertified`]); a basis only for a
//! presentation with the same family name and slots, and a masters file only
//! with the library whose identity it records; a library residual is named by
//! its id and by its node and key, and both must agree. Versions are the
//! schema strings; there is no source fingerprint.
//!
//! [`PSweepCacheLayout`] is the layout of the lasting local cache of learned
//! structures and plans, keyed as the solver keys them: per family the
//! structures of its sectors and dot states, per request digest the plan and
//! the points. The versions of the solver's files are part of the path, so a
//! RustRed of other versions opens another directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::algebra::{Coefficient, CoefficientContext, ExactAlgebraLimits, PlainText};
use crate::family::IntegralKey;
use crate::solver::tangent_sweep::{ExactRequest, SECTOR_STRUCTURE_VERSION};

use super::basis::parse_coefficient;
use super::error::PError;
use super::library::{PBasis, PLibrary, POutsideKey, PReduction, PStatistics, PTerm};
use super::sweep::{SweepReportFile, SweepSlots, sum_labels};
use super::tag::GammaTag;
use super::{PTerminalId, PresentationId};

/// Schema of a basis file.
pub const SWEEP_BASIS_SCHEMA: &str = "rustred.tangent-sweep-basis.v1";
/// Schema of a masters file.
pub const TERMINAL_MASTERS_SCHEMA: &str = "rustred.p-terminal-masters.v1";
/// Schema of the index of a directory of sweep data.
pub const SWEEP_DATA_SCHEMA: &str = "rustred.p-sweep-data.v1";
/// The index file of a directory of sweep data.
pub const SWEEP_DATA_INDEX: &str = "INDEX.json";
/// The directory of the results of a family.
pub const RESULTS_DIRECTORY: &str = "results";

// --------------------------------------------------------------- the files

/// The box a basis is complete for: positive powers only on the lines of the
/// top, at most one except on the dotted slots, and numerator rank plus
/// pinched lines of the top at most `rank_and_pinched`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepBasisBox {
    /// `(slot, largest power)`.
    pub dotted: Vec<(usize, i64)>,
    pub rank_and_pinched: i64,
}

impl SweepBasisBox {
    /// Whether the integral `powers` of the family lies in the box of the top
    /// sector `top`.
    pub fn contains(&self, top: &[usize], powers: &[i64]) -> bool {
        let mut rank = 0;
        let mut pinched = 0;
        for (slot, &power) in powers.iter().enumerate() {
            let line = top.contains(&slot);
            if power > 0 {
                let largest = self
                    .dotted
                    .iter()
                    .find(|(dotted, _)| *dotted == slot)
                    .map_or(1, |(_, largest)| *largest);
                if !line || power > largest {
                    return false;
                }
            } else {
                rank += -power;
                pinched += i64::from(line);
            }
        }
        rank + pinched <= self.rank_and_pinched
    }
}

/// One terminal outside the basis, as a combination of terminals of the basis:
/// `dropped = sum coefficient * terminals[index]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepRelation {
    pub dropped: Vec<i64>,
    /// `(index into the terminals, numerator, denominator)`.
    pub terms: Vec<(usize, String, String)>,
}

/// `rustred.tangent-sweep-basis.v1`: independent terminals of a family and the
/// relations of the other terminals of a box, exact in the dimension. The
/// integrals are those of the family's slots (`q.q = -1`, the library's
/// sign).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepBasisFile {
    pub schema: String,
    pub digest: String,
    pub family: SweepSlots,
    /// Lines of the top sector (slots).
    pub top: Vec<usize>,
    #[serde(rename = "box")]
    pub bounds: SweepBasisBox,
    /// The independent terminals, in order.
    pub terminals: Vec<Vec<i64>>,
    pub relations: Vec<SweepRelation>,
}

/// One term of a masters row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepMasterTerm {
    pub basis: SweepMasterBasis,
    /// `(m, e)` pairs of the Gamma tag.
    pub tag: Vec<(i8, i16)>,
    /// `(numerator)/(denominator)`.
    pub coefficient: String,
}

/// The basis element of a term, as a consumer names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum SweepMasterBasis {
    Unit,
    Master(String),
    /// A residual terminal of the library: its id and what
    /// [`PLibrary::residual_terminal`] names.
    Residual {
        id: u32,
        node: String,
        key: Vec<i64>,
    },
}

/// What the tables give for one terminal alone (the rows the terminal step of
/// the sweep keeps have these fields).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepMastersRow {
    pub terminal: Vec<i64>,
    /// The dimension of the reduction (the loops).
    pub dimension: i64,
    pub terms: Vec<SweepMasterTerm>,
    /// The nonzero conditions of the reduction, `(numerator)/(denominator)`.
    pub conditions: Vec<String>,
    /// Keys of boxed nodes reduced outside their certified sets: node,
    /// presentation, powers.
    pub outside: Vec<(String, u32, Vec<i64>)>,
}

/// `rustred.p-terminal-masters.v1`: terminals of a family on the masters of
/// one library.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepMastersFile {
    pub schema: String,
    pub digest: String,
    /// [`PLibrary::identity`].
    pub library: String,
    pub family: String,
    pub rows: Vec<SweepMastersRow>,
}

/// A file of an index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepDataFile {
    /// Relative to the directory of the data.
    pub file: String,
    pub digest: String,
}

/// The files of one family.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepDataFamily {
    pub family: String,
    /// The blake3 hex of the family's slots ([`slots_digest`]).
    pub slots: String,
    pub bases: Vec<SweepDataFile>,
    pub masters: Vec<SweepDataFile>,
}

/// A result of an index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepDataResult {
    /// The digest of the demand.
    pub digest: String,
    pub family: String,
    pub file: String,
    pub sums: usize,
    /// The digest of the basis whose terminals the result is on.
    pub basis: String,
}

/// `rustred.p-sweep-data.v1`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweepDataIndex {
    pub schema: String,
    /// [`PLibrary::identity`] of the library the data are bound to.
    pub library: String,
    pub families: Vec<SweepDataFamily>,
    pub results: Vec<SweepDataResult>,
}

// ------------------------------------------------------------------ digests

/// The blake3 hex of the JSON text of a value.
fn json_digest<T: Serialize>(value: &T) -> Result<String, String> {
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

/// The digest of a family's slots (name, loops and slots).
pub fn slots_digest(slots: &SweepSlots) -> Result<String, String> {
    json_digest(slots)
}

/// Files whose `digest` is of their own content.
pub trait SealedFile: Serialize + Clone {
    fn digest_field(&mut self) -> &mut String;

    /// The digest of the content: the JSON text with an empty `digest`.
    fn content_digest(&self) -> Result<String, String> {
        let mut copy = self.clone();
        copy.digest_field().clear();
        json_digest(&copy)
    }

    /// Set the digest.
    fn seal(mut self) -> Result<Self, String> {
        let digest = self.content_digest()?;
        *self.digest_field() = digest;
        Ok(self)
    }

    /// The recorded digest is the content's.
    fn check_digest(&self) -> Result<(), String> {
        let digest = self.content_digest()?;
        let mut copy = self.clone();
        if *copy.digest_field() != digest {
            return Err(format!(
                "the digest {:?} is not that of the content ({digest})",
                copy.digest_field()
            ));
        }
        Ok(())
    }
}

impl SealedFile for SweepBasisFile {
    fn digest_field(&mut self) -> &mut String {
        &mut self.digest
    }
}

impl SealedFile for SweepMastersFile {
    fn digest_field(&mut self) -> &mut String {
        &mut self.digest
    }
}

// ------------------------------------------------------------------- basis

fn limits() -> ExactAlgebraLimits {
    ExactAlgebraLimits::default()
}

/// A coefficient of a file.
fn coefficient(
    context: &CoefficientContext,
    numerator: &str,
    denominator: &str,
) -> Result<Coefficient, String> {
    let part =
        |text: &str| parse_coefficient(context, text, limits()).map_err(|error| error.to_string());
    let denominator = part(denominator)?;
    if denominator.is_zero() {
        return Err("a zero denominator".into());
    }
    context
        .try_div(&part(numerator)?, &denominator, limits())
        .map_err(|error| error.to_string())
}

/// `(numerator, denominator)` of a coefficient.
pub fn coefficient_texts(coefficient: &Coefficient) -> (String, String) {
    (
        coefficient.numerator.plain_text(),
        coefficient.denominator.plain_text(),
    )
}

/// `(numerator)/(denominator)` of a coefficient.
pub fn coefficient_text(coefficient: &Coefficient) -> String {
    let (numerator, denominator) = coefficient_texts(coefficient);
    format!("({numerator})/({denominator})")
}

/// A coefficient written as one text.
fn coefficient_of(context: &CoefficientContext, text: &str) -> Result<Coefficient, String> {
    parse_coefficient(context, text, limits()).map_err(|error| error.to_string())
}

impl SweepBasisFile {
    /// A sealed basis file.
    pub fn new(
        family: SweepSlots,
        top: Vec<usize>,
        bounds: SweepBasisBox,
        terminals: Vec<Vec<i64>>,
        relations: Vec<SweepRelation>,
    ) -> Result<Self, String> {
        let file = Self {
            schema: SWEEP_BASIS_SCHEMA.into(),
            digest: String::new(),
            family,
            top,
            bounds,
            terminals,
            relations,
        }
        .seal()?;
        file.check()?;
        Ok(file)
    }

    /// Schema, digest, distinct terminals of the family's arity in the box,
    /// relations of distinct terminals outside the basis with indices in range.
    pub fn check(&self) -> Result<(), String> {
        if self.schema != SWEEP_BASIS_SCHEMA {
            return Err(format!(
                "schema {:?}, not {SWEEP_BASIS_SCHEMA:?}",
                self.schema
            ));
        }
        self.check_digest()?;
        let slots = self.family.slots.len();
        if self.top.is_empty() || self.top.iter().any(|&line| line >= slots) {
            return Err(format!("the top {:?} is not of {slots} slots", self.top));
        }
        let mut seen = BTreeSet::new();
        for terminal in self
            .terminals
            .iter()
            .chain(self.relations.iter().map(|r| &r.dropped))
        {
            if terminal.len() != slots {
                return Err(format!("the terminal {terminal:?} is not of {slots} slots"));
            }
            if !seen.insert(terminal) {
                return Err(format!("the terminal {terminal:?} is listed twice"));
            }
        }
        for relation in &self.relations {
            if let Some((index, _, _)) = relation
                .terms
                .iter()
                .find(|(index, _, _)| *index >= self.terminals.len())
            {
                return Err(format!(
                    "a relation of {:?} names the terminal {index} of {}",
                    relation.dropped,
                    self.terminals.len()
                ));
            }
        }
        Ok(())
    }

    /// The terminals as keys.
    pub fn keys(&self) -> Result<Vec<IntegralKey>, String> {
        self.terminals
            .iter()
            .map(|powers| {
                IntegralKey::try_new(powers.iter().copied()).map_err(|error| error.to_string())
            })
            .collect()
    }

    /// The relations with their coefficients in `context`.
    #[allow(clippy::type_complexity)]
    pub fn relations_in(
        &self,
        context: &CoefficientContext,
    ) -> Result<Vec<(Vec<i64>, Vec<(usize, Coefficient)>)>, String> {
        self.relations
            .iter()
            .map(|relation| {
                let terms = relation
                    .terms
                    .iter()
                    .map(|(index, numerator, denominator)| {
                        Ok((*index, coefficient(context, numerator, denominator)?))
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                Ok((relation.dropped.clone(), terms))
            })
            .collect()
    }

    /// Whether every key of the sums lies in the box.
    pub fn holds<'a>(&self, keys: impl IntoIterator<Item = &'a IntegralKey>) -> bool {
        keys.into_iter()
            .all(|key| self.bounds.contains(&self.top, key.powers()))
    }

    /// Sums of terminals (any of the basis and of the dropped ones) on the
    /// terminals of the basis, exactly: a dropped terminal is replaced by its
    /// relation. A terminal that is neither is an error.
    pub fn express(
        &self,
        context: &CoefficientContext,
        terminals: &[Vec<i64>],
        sums: &[Vec<Coefficient>],
    ) -> Result<Vec<Vec<Coefficient>>, String> {
        let position: BTreeMap<&Vec<i64>, usize> = self
            .terminals
            .iter()
            .enumerate()
            .map(|(index, terminal)| (terminal, index))
            .collect();
        let relations = self.relations_in(context)?;
        let dropped: BTreeMap<&Vec<i64>, &Vec<(usize, Coefficient)>> = relations
            .iter()
            .map(|(terminal, terms)| (terminal, terms))
            .collect();
        sums.iter()
            .map(|sum| {
                if sum.len() != terminals.len() {
                    return Err(format!(
                        "{} coefficients for {} terminals",
                        sum.len(),
                        terminals.len()
                    ));
                }
                let mut parts: Vec<Vec<Coefficient>> = vec![Vec::new(); self.terminals.len()];
                for (terminal, weight) in terminals.iter().zip(sum) {
                    if weight.is_zero() {
                        continue;
                    }
                    if let Some(&index) = position.get(terminal) {
                        parts[index].push(weight.clone());
                    } else if let Some(terms) = dropped.get(terminal) {
                        for (index, value) in terms.iter() {
                            parts[*index].push(
                                context
                                    .try_mul(weight, value, limits())
                                    .map_err(|error| error.to_string())?,
                            );
                        }
                    } else {
                        return Err(format!(
                            "the terminal {terminal:?} is neither in the basis nor eliminated by one of its relations"
                        ));
                    }
                }
                parts
                    .into_iter()
                    .map(|values| sum_of(context, values))
                    .collect()
            })
            .collect()
    }
}

/// The sum of coefficients, in pairs.
fn sum_of(
    context: &CoefficientContext,
    mut values: Vec<Coefficient>,
) -> Result<Coefficient, String> {
    while values.len() > 1 {
        values = values
            .chunks(2)
            .map(|pair| match pair {
                [a, b] => context
                    .try_add(a, b, limits())
                    .map_err(|error| error.to_string()),
                rest => Ok(rest[0].clone()),
            })
            .collect::<Result<_, _>>()?;
    }
    Ok(values.pop().unwrap_or_else(|| context.zero()))
}

// ----------------------------------------------------------------- masters

impl SweepMastersFile {
    /// The rows of terminals of the presentation `family` through `library`;
    /// a key retained by a request (an id local to the process) cannot be
    /// kept.
    pub fn of(
        library: &PLibrary,
        family: &str,
        rows: &[(IntegralKey, PReduction)],
    ) -> Result<Self, PError> {
        let refuse = |message: String| PError::Contract(format!("masters of {family}: {message}"));
        let rows = rows
            .iter()
            .map(|(terminal, reduction)| {
                let terms = reduction
                    .terms
                    .iter()
                    .map(|term| {
                        let basis = match &term.basis {
                            PBasis::Unit => SweepMasterBasis::Unit,
                            PBasis::Master(name) => SweepMasterBasis::Master(name.clone()),
                            PBasis::Residual(id) => {
                                let named = library.residual_terminal(*id)?.ok_or_else(|| {
                                    refuse(format!("residual {} is unknown", id.0))
                                })?;
                                if named.retained.is_some() || id.0 as usize >= library.terminals().len() {
                                    return Err(refuse(format!(
                                        "{:?} keeps the key {:?} of {} that the library does not reduce",
                                        terminal.powers(),
                                        named.key.powers(),
                                        named.node
                                    )));
                                }
                                SweepMasterBasis::Residual {
                                    id: id.0,
                                    node: named.node,
                                    key: named.key.powers().to_vec(),
                                }
                            }
                        };
                        Ok(SweepMasterTerm {
                            basis,
                            tag: term.tag.exponents().to_vec(),
                            coefficient: coefficient_text(&term.coefficient),
                        })
                    })
                    .collect::<Result<Vec<_>, PError>>()?;
                Ok(SweepMastersRow {
                    terminal: terminal.powers().to_vec(),
                    dimension: reduction.dimension,
                    terms,
                    conditions: reduction
                        .nonzero_conditions
                        .iter()
                        .map(coefficient_text)
                        .collect(),
                    outside: reduction
                        .outside_certified
                        .iter()
                        .map(|key| (key.node.clone(), key.presentation.0, key.powers.clone()))
                        .collect(),
                })
            })
            .collect::<Result<Vec<_>, PError>>()?;
        Self {
            schema: TERMINAL_MASTERS_SCHEMA.into(),
            digest: String::new(),
            library: library.identity(),
            family: family.into(),
            rows,
        }
        .seal()
        .map_err(refuse)
    }

    /// Schema, digest, distinct terminals.
    pub fn check(&self) -> Result<(), String> {
        if self.schema != TERMINAL_MASTERS_SCHEMA {
            return Err(format!(
                "schema {:?}, not {TERMINAL_MASTERS_SCHEMA:?}",
                self.schema
            ));
        }
        self.check_digest()?;
        let mut seen = BTreeSet::new();
        for row in &self.rows {
            if !seen.insert(&row.terminal) {
                return Err(format!("the terminal {:?} has two rows", row.terminal));
            }
        }
        Ok(())
    }

    /// The rows as reductions of `library`, which must be the one the file
    /// records; every residual must name the same terminal in it.
    pub fn reductions(&self, library: &PLibrary) -> Result<BTreeMap<Vec<i64>, PReduction>, String> {
        if self.library != library.identity() {
            return Err(format!(
                "the rows are of the library {}, not {}",
                self.library,
                library.identity()
            ));
        }
        let presentation = library
            .presentations()
            .iter()
            .find(|presentation| presentation.family.name() == self.family)
            .ok_or_else(|| format!("the library has no presentation {}", self.family))?;
        let context = library.coefficient_context();
        let mut rows = BTreeMap::new();
        for row in &self.rows {
            if row.terminal.len() != presentation.slots.len() {
                return Err(format!(
                    "the terminal {:?} is of another arity",
                    row.terminal
                ));
            }
            let mut terms = Vec::with_capacity(row.terms.len());
            for term in &row.terms {
                let basis = match &term.basis {
                    SweepMasterBasis::Unit => PBasis::Unit,
                    SweepMasterBasis::Master(name) => PBasis::Master(name.clone()),
                    SweepMasterBasis::Residual { id, node, key } => {
                        let named = library
                            .residual_terminal(PTerminalId(*id))
                            .map_err(|error| error.to_string())?;
                        match named {
                            Some(named)
                                if named.retained.is_none()
                                    && (*id as usize) < library.terminals().len()
                                    && &named.node == node
                                    && named.key.powers() == key.as_slice() => {}
                            _ => {
                                return Err(format!(
                                    "the residual {id} ({node} {key:?}) is not that terminal of the library"
                                ));
                            }
                        }
                        PBasis::Residual(PTerminalId(*id))
                    }
                };
                terms.push(PTerm {
                    basis,
                    tag: GammaTag::from_pairs(term.tag.iter().copied())
                        .map_err(|error| error.to_string())?,
                    coefficient: coefficient_of(context, &term.coefficient)?,
                });
            }
            let conditions = row
                .conditions
                .iter()
                .map(|text| coefficient_of(context, text))
                .collect::<Result<Vec<_>, String>>()?;
            if row.dimension != i64::from(presentation.loops) {
                return Err(format!(
                    "the row of {:?} has the dimension {}, not {}",
                    row.terminal, row.dimension, presentation.loops
                ));
            }
            rows.insert(
                row.terminal.clone(),
                PReduction {
                    dimension: row.dimension,
                    terms,
                    nonzero_conditions: conditions,
                    statistics: PStatistics::default(),
                    outside_certified: row
                        .outside
                        .iter()
                        .map(|(node, presentation, powers)| POutsideKey {
                            node: node.clone(),
                            presentation: PresentationId(*presentation),
                            powers: powers.clone(),
                        })
                        .collect(),
                    relation_cache: Default::default(),
                },
            );
        }
        Ok(rows)
    }
}

// ------------------------------------------------------------------- index

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))
}

/// Write a JSON file (pretty, with a final newline) under a temporary name,
/// then rename.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let mut text = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    text.push(b'\n');
    let temporary = path.with_extension(format!(
        "tmp{}-{}",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&temporary, text)
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// A plain relative path of a directory of data.
fn plain(file: &str) -> Result<&str, String> {
    let path = Path::new(file);
    if file.is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(format!("{file:?} is not a plain relative path"));
    }
    Ok(file)
}

fn file_name(path: &Path, directory: &Path) -> Result<String, String> {
    Ok(path
        .strip_prefix(directory)
        .map_err(|error| error.to_string())?
        .to_string_lossy()
        .replace('\\', "/"))
}

fn sorted_files(directory: &Path, keep: impl Fn(&str) -> bool) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    match std::fs::read_dir(directory) {
        Ok(entries) => {
            for entry in entries {
                let path = entry.map_err(|error| error.to_string())?.path();
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("");
                if path.is_file() && keep(name) {
                    files.push(path);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("{}: {error}", directory.display())),
    }
    files.sort();
    Ok(files)
}

impl SweepDataIndex {
    /// The index of the files of `directory` (every file checked): per family
    /// directory its `basis*.json`, `masters*.json` and `results/*.json`.
    pub fn build(directory: &Path, library: &str) -> Result<Self, String> {
        let mut families = Vec::new();
        let mut results = Vec::new();
        let mut names: Vec<PathBuf> = std::fs::read_dir(directory)
            .map_err(|error| format!("{}: {error}", directory.display()))?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.is_dir())
            .collect();
        names.sort();
        for family_directory in names {
            let family = family_directory
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| format!("{}: not a family name", family_directory.display()))?
                .to_owned();
            let json = |prefix: &'static str| {
                move |name: &str| name.starts_with(prefix) && name.ends_with(".json")
            };
            let mut entry = SweepDataFamily {
                family: family.clone(),
                slots: String::new(),
                bases: Vec::new(),
                masters: Vec::new(),
            };
            let mut bases = BTreeMap::new();
            for path in sorted_files(&family_directory, json("basis"))? {
                let basis: SweepBasisFile = read_json(&path)?;
                basis
                    .check()
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                if basis.family.name != family {
                    return Err(format!(
                        "{}: a basis of the family {}",
                        path.display(),
                        basis.family.name
                    ));
                }
                let slots = slots_digest(&basis.family)?;
                if !entry.slots.is_empty() && entry.slots != slots {
                    return Err(format!(
                        "{}: other slots than the other bases",
                        path.display()
                    ));
                }
                entry.slots = slots;
                bases.insert(basis.digest.clone(), basis.terminals.clone());
                entry.bases.push(SweepDataFile {
                    file: file_name(&path, directory)?,
                    digest: basis.digest,
                });
            }
            let mut covered = BTreeSet::new();
            for path in sorted_files(&family_directory, json("masters"))? {
                let masters: SweepMastersFile = read_json(&path)?;
                masters
                    .check()
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                if masters.library != library || masters.family != family {
                    return Err(format!(
                        "{}: rows of {} in the library {}, not of {family} in {library}",
                        path.display(),
                        masters.family,
                        masters.library
                    ));
                }
                for row in &masters.rows {
                    if !covered.insert(row.terminal.clone()) {
                        return Err(format!(
                            "{}: the terminal {:?} has a row in another file too",
                            path.display(),
                            row.terminal
                        ));
                    }
                }
                entry.masters.push(SweepDataFile {
                    file: file_name(&path, directory)?,
                    digest: masters.digest,
                });
            }
            for path in sorted_files(&family_directory.join(RESULTS_DIRECTORY), |name| {
                name.ends_with(".json")
            })? {
                let report: SweepReportFile = read_json(&path)?;
                if report.status != "ok" || report.sums.is_empty() {
                    return Err(format!("{}: not a finished reduction", path.display()));
                }
                let basis = bases
                    .iter()
                    .find(|(_, terminals)| **terminals == report.terminals)
                    .map(|(digest, _)| digest.clone())
                    .ok_or_else(|| {
                        format!(
                            "{}: its terminals are not those of a basis of {family}",
                            path.display()
                        )
                    })?;
                if results
                    .iter()
                    .any(|result: &SweepDataResult| result.digest == report.digest)
                {
                    return Err(format!(
                        "{}: a second result of {}",
                        path.display(),
                        report.digest
                    ));
                }
                results.push(SweepDataResult {
                    digest: report.digest.clone(),
                    family: family.clone(),
                    file: file_name(&path, directory)?,
                    sums: report.sums.len(),
                    basis,
                });
            }
            if entry.bases.is_empty() && (!entry.masters.is_empty()) {
                return Err(format!("{family}: masters without a basis"));
            }
            if !entry.bases.is_empty() {
                families.push(entry);
            }
        }
        Ok(Self {
            schema: SWEEP_DATA_SCHEMA.into(),
            library: library.into(),
            families,
            results,
        })
    }

    /// Every file named once, with a plain relative path.
    fn check(&self) -> Result<(), String> {
        if self.schema != SWEEP_DATA_SCHEMA {
            return Err(format!(
                "schema {:?}, not {SWEEP_DATA_SCHEMA:?}",
                self.schema
            ));
        }
        let mut files = BTreeSet::new();
        let mut names = BTreeSet::new();
        for family in &self.families {
            if !names.insert(&family.family) {
                return Err(format!("the family {} is listed twice", family.family));
            }
            for file in family.bases.iter().chain(&family.masters) {
                if !files.insert(plain(&file.file)?) {
                    return Err(format!("{} is listed twice", file.file));
                }
            }
        }
        for result in &self.results {
            if !files.insert(plain(&result.file)?) {
                return Err(format!("{} is listed twice", result.file));
            }
        }
        Ok(())
    }
}

// ------------------------------------------------------------------- store

/// How often a [`PSweepData`] served a request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PSweepDataStatistics {
    /// Requests answered by a stored result.
    pub results: usize,
    /// Requests reduced onto the terminals of a stored basis (attempted).
    pub bases: usize,
    /// Of those, the requests that needed a terminal the basis does not cover
    /// and were swept again with the driver's own choice.
    pub fallbacks: usize,
    /// Terminals taken to the masters by a stored row.
    pub rows: usize,
}

/// A directory of sweep data ([`SWEEP_DATA_SCHEMA`]), read-only. Files are
/// read when first needed and checked when read.
#[allow(clippy::type_complexity)]
pub struct PSweepData {
    directory: PathBuf,
    index: SweepDataIndex,
    bases: Mutex<BTreeMap<String, Arc<SweepBasisFile>>>,
    masters: Mutex<BTreeMap<String, Arc<BTreeMap<Vec<i64>, PReduction>>>>,
    results: AtomicUsize,
    fixed: AtomicUsize,
    fallbacks: AtomicUsize,
    rows: AtomicUsize,
}

impl fmt::Debug for PSweepData {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PSweepData")
            .field("directory", &self.directory)
            .field("families", &self.index.families.len())
            .field("results", &self.index.results.len())
            .finish()
    }
}

/// A failure of the data of a presentation.
fn data_error(directory: &Path, message: impl fmt::Display) -> PError {
    PError::Contract(format!("sweep data {}: {message}", directory.display()))
}

impl PSweepData {
    /// Open a directory: its index is read and checked, every file it lists
    /// must exist.
    pub fn open(directory: &Path) -> Result<Self, PError> {
        let index: SweepDataIndex = read_json(&directory.join(SWEEP_DATA_INDEX))
            .map_err(|message| data_error(directory, message))?;
        index
            .check()
            .map_err(|message| data_error(directory, message))?;
        for file in index
            .families
            .iter()
            .flat_map(|family| family.bases.iter().chain(&family.masters))
            .map(|file| &file.file)
            .chain(index.results.iter().map(|result| &result.file))
        {
            if !directory.join(file).is_file() {
                return Err(data_error(directory, format!("{file} is missing")));
            }
        }
        Ok(Self {
            directory: directory.to_owned(),
            index,
            bases: Mutex::new(BTreeMap::new()),
            masters: Mutex::new(BTreeMap::new()),
            results: AtomicUsize::new(0),
            fixed: AtomicUsize::new(0),
            fallbacks: AtomicUsize::new(0),
            rows: AtomicUsize::new(0),
        })
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn index(&self) -> &SweepDataIndex {
        &self.index
    }

    /// The identity of the library the data are bound to.
    pub fn library_identity(&self) -> &str {
        &self.index.library
    }

    pub fn statistics(&self) -> PSweepDataStatistics {
        PSweepDataStatistics {
            results: self.results.load(Ordering::Relaxed),
            bases: self.fixed.load(Ordering::Relaxed),
            fallbacks: self.fallbacks.load(Ordering::Relaxed),
            rows: self.rows.load(Ordering::Relaxed),
        }
    }

    fn error(&self, message: impl fmt::Display) -> PError {
        data_error(&self.directory, message)
    }

    /// The entry of a presentation of `library`: its family name and slots.
    fn family(
        &self,
        library: &PLibrary,
        presentation: PresentationId,
    ) -> Result<Option<&SweepDataFamily>, PError> {
        let presentation = library.presentation(presentation);
        let Some(family) = self
            .index
            .families
            .iter()
            .find(|family| family.family == presentation.family.name())
        else {
            return Ok(None);
        };
        let slots = slots_digest(&SweepSlots::of(presentation)).map_err(|e| self.error(e))?;
        Ok((family.slots == slots).then_some(family))
    }

    /// A basis file, read and checked once.
    fn basis_file(&self, file: &SweepDataFile) -> Result<Arc<SweepBasisFile>, PError> {
        if let Some(basis) = self
            .bases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&file.file)
        {
            return Ok(basis.clone());
        }
        let path = self.directory.join(&file.file);
        let basis: SweepBasisFile = read_json(&path).map_err(|e| self.error(e))?;
        basis
            .check()
            .map_err(|message| self.error(format!("{}: {message}", file.file)))?;
        if basis.digest != file.digest {
            return Err(self.error(format!("{}: another digest than the index's", file.file)));
        }
        let basis = Arc::new(basis);
        self.bases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(file.file.clone(), basis.clone());
        Ok(basis)
    }

    /// The bases of a presentation of `library`.
    pub fn bases(
        &self,
        library: &PLibrary,
        presentation: PresentationId,
    ) -> Result<Vec<Arc<SweepBasisFile>>, PError> {
        let Some(family) = self.family(library, presentation)? else {
            return Ok(Vec::new());
        };
        family
            .bases
            .iter()
            .map(|file| self.basis_file(file))
            .collect()
    }

    /// The terminals of the basis of the presentation whose top holds the
    /// request's and whose box holds every key of it; of several, the one with
    /// the fewest terminals (the first listed of those). A later basis that
    /// writes more terminals through relations (found, for example, in larger
    /// boxes) so supersedes an earlier one for new sweeps, while results stay
    /// on the basis they name.
    pub fn fixed_terminals(
        &self,
        library: &PLibrary,
        presentation: PresentationId,
        request: &ExactRequest,
    ) -> Result<Option<Vec<IntegralKey>>, PError> {
        let chosen = self
            .bases(library, presentation)?
            .into_iter()
            .filter(|basis| {
                request.top.iter().all(|line| basis.top.contains(line))
                    && basis.holds(request.sums.iter().flatten().map(|(key, _)| key))
            })
            .min_by_key(|basis| basis.terminals.len());
        let Some(basis) = chosen else {
            return Ok(None);
        };
        self.fixed.fetch_add(1, Ordering::Relaxed);
        basis.keys().map(Some).map_err(|e| self.error(e))
    }

    /// The stored result of the demand `digest` of a presentation, on its
    /// terminals, in the library's context; `None` when there is none. A result that
    /// does not record every value as certified is an error unless
    /// `accept_uncertified`.
    #[allow(clippy::type_complexity)]
    pub fn result(
        &self,
        library: &PLibrary,
        presentation: PresentationId,
        digest: &str,
        accept_uncertified: bool,
    ) -> Result<Option<(Vec<IntegralKey>, Vec<Vec<Coefficient>>)>, PError> {
        let Some(entry) = self
            .index
            .results
            .iter()
            .find(|result| result.digest == digest)
        else {
            return Ok(None);
        };
        let Some(family) = self.family(library, presentation)? else {
            return Ok(None);
        };
        if entry.family != family.family {
            return Ok(None);
        }
        let path = self.directory.join(&entry.file);
        let report: SweepReportFile = read_json(&path).map_err(|e| self.error(e))?;
        if report.digest != digest || report.sums.len() != entry.sums {
            return Err(self.error(format!("{}: not the result the index names", entry.file)));
        }
        if !accept_uncertified && report.uncertified() != Some(0) {
            return Err(self.error(format!(
                "{}: not every value certified ({:?} uncertified); set accept_uncertified to use it",
                entry.file,
                report.uncertified()
            )));
        }
        // The digest does not see the order of the sums in the result.
        let labels: Vec<String> = report.sums.iter().map(|sum| sum.label.clone()).collect();
        if labels != sum_labels(report.sums.len()) {
            return Err(self.error(format!(
                "{}: the sums are labelled {labels:?}, not in the order of the demand",
                entry.file
            )));
        }
        let basis = family
            .bases
            .iter()
            .find(|file| file.digest == entry.basis)
            .ok_or_else(|| self.error(format!("{}: its basis is not listed", entry.file)))?;
        if self.basis_file(basis)?.terminals != report.terminals {
            return Err(self.error(format!("{}: other terminals than its basis", entry.file)));
        }
        let reduction = report
            .reduction(library.coefficient_context())
            .map_err(|message| self.error(format!("{}: {message}", entry.file)))?;
        self.results.fetch_add(1, Ordering::Relaxed);
        Ok(Some(reduction))
    }

    /// The stored rows of the terminals of a presentation, read and checked
    /// once; `None` without rows or when they are of another library.
    #[allow(clippy::type_complexity)]
    pub fn masters(
        &self,
        library: &PLibrary,
        presentation: PresentationId,
    ) -> Result<Option<Arc<BTreeMap<Vec<i64>, PReduction>>>, PError> {
        if self.index.library != library.identity() {
            return Ok(None);
        }
        let Some(family) = self.family(library, presentation)? else {
            return Ok(None);
        };
        if family.masters.is_empty() {
            return Ok(None);
        }
        if let Some(rows) = self
            .masters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&family.family)
        {
            return Ok(Some(rows.clone()));
        }
        let mut rows = BTreeMap::new();
        for file in &family.masters {
            let path = self.directory.join(&file.file);
            let masters: SweepMastersFile = read_json(&path).map_err(|e| self.error(e))?;
            masters
                .check()
                .map_err(|message| self.error(format!("{}: {message}", file.file)))?;
            if masters.digest != file.digest || masters.family != family.family {
                return Err(self.error(format!("{}: not the file the index names", file.file)));
            }
            rows.extend(
                masters
                    .reductions(library)
                    .map_err(|message| self.error(format!("{}: {message}", file.file)))?,
            );
        }
        let rows = Arc::new(rows);
        self.masters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(family.family.clone(), rows.clone());
        Ok(Some(rows))
    }

    /// Count a terminal taken to the masters by a stored row.
    pub(crate) fn count_row(&self) {
        self.rows.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a request that left a stored basis for the driver's choice.
    pub(crate) fn count_fallback(&self) {
        self.fallbacks.fetch_add(1, Ordering::Relaxed);
    }

    /// Read and check every file (the checks of a load, all at once); with a
    /// library also the masters rows against it and the families against its
    /// presentations. Returns the number of files checked.
    pub fn verify(&self, library: Option<&PLibrary>) -> Result<usize, PError> {
        let mut checked = 0;
        for family in &self.index.families {
            let presentation = match library {
                Some(library) => Some(
                    library
                        .presentations()
                        .iter()
                        .position(|presentation| presentation.family.name() == family.family)
                        .map(|index| PresentationId(index as u32))
                        .ok_or_else(|| {
                            self.error(format!("the library has no presentation {}", family.family))
                        })?,
                ),
                None => None,
            };
            for file in &family.bases {
                let basis = self.basis_file(file)?;
                if slots_digest(&basis.family).map_err(|e| self.error(e))? != family.slots {
                    return Err(self.error(format!("{}: other slots than the index's", file.file)));
                }
                checked += 1;
            }
            if let (Some(library), Some(presentation)) = (library, presentation) {
                if self.family(library, presentation)?.is_none() {
                    return Err(self.error(format!(
                        "{}: other slots than the library's presentation",
                        family.family
                    )));
                }
                if self.index.library != library.identity() {
                    return Err(self.error(format!(
                        "bound to the library {}, not {}",
                        self.index.library,
                        library.identity()
                    )));
                }
                if self.masters(library, presentation)?.is_some() {
                    checked += family.masters.len();
                }
            }
        }
        for result in &self.index.results {
            let path = self.directory.join(&result.file);
            let report: SweepReportFile = read_json(&path).map_err(|e| self.error(e))?;
            let family = self
                .index
                .families
                .iter()
                .find(|family| family.family == result.family)
                .ok_or_else(|| {
                    self.error(format!("{}: no family {}", result.file, result.family))
                })?;
            let basis = family
                .bases
                .iter()
                .find(|file| file.digest == result.basis)
                .ok_or_else(|| self.error(format!("{}: its basis is not listed", result.file)))?;
            let basis = self.basis_file(basis)?;
            if report.digest != result.digest
                || report.status != "ok"
                || report.sums.len() != result.sums
                || report.terminals != basis.terminals
            {
                return Err(self.error(format!("{}: not the result the index names", result.file)));
            }
            if let Some(library) = library {
                report
                    .reduction(library.coefficient_context())
                    .map_err(|message| self.error(format!("{}: {message}", result.file)))?;
            }
            checked += 1;
        }
        Ok(checked)
    }
}

// ------------------------------------------------------------------- cache

/// Where the lasting local cache of a family is: `<root>/f2/<family>-<slots>`
/// with `structures/` (shared by every request of the family), `masters/` (the
/// rows of the terminal step, one file per library, shared by every request of
/// the family) and `requests/<digest16>/` (plan and points of one request). `f2` is
/// the format of the structure files; a structure, a plan and a file of points say
/// themselves what they are of, so no other version is in the name.
///
/// The directories of the family in earlier layouts (`<root>/v<versions>/..`, and
/// `<root>/f<n>/..` of another format) are read, never written: their structures in
/// place, their rows and the plan and points of a request copied over the first
/// time they are wanted ([`Self::adopt_rows`], [`Self::adopt_request`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PSweepCacheLayout {
    pub family: PathBuf,
    pub structures: PathBuf,
    /// The structures of the family in the directories of earlier layouts.
    pub older: Vec<PathBuf>,
    /// The directories of the family in earlier layouts, the newest first.
    pub older_families: Vec<PathBuf>,
    pub masters: PathBuf,
    pub requests: PathBuf,
}

/// The format of the structure files, as a directory name.
pub fn sweep_cache_versions() -> String {
    format!("f{SECTOR_STRUCTURE_VERSION}")
}

impl PSweepCacheLayout {
    pub fn new(root: &Path, slots: &SweepSlots) -> Result<Self, String> {
        let name: String = slots
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "_.-".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let digest = slots_digest(slots)?;
        let name = format!("{name}-{}", &digest[..16]);
        let present = sweep_cache_versions();
        // Earlier layouts: `v<versions>`, and the directories of other formats.
        let earlier = |version: &str| {
            version.starts_with('v') || (version.starts_with('f') && version != present)
        };
        let mut older_families: Vec<PathBuf> = std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| {
                let version = path.file_name().and_then(|name| name.to_str());
                version.is_some_and(earlier)
            })
            .map(|path| path.join(&name))
            .filter(|path| path.is_dir())
            .collect();
        older_families.sort_unstable_by(|a, b| b.cmp(a));
        let older = older_families
            .iter()
            .map(|family| family.join("structures"))
            .filter(|path| path.is_dir())
            .collect();
        let family = root.join(sweep_cache_versions()).join(name);
        Ok(Self {
            older,
            older_families,
            structures: family.join("structures"),
            masters: family.join("masters"),
            requests: family.join("requests"),
            family,
        })
    }

    /// Copy the files of rows of the terminal step that an earlier layout has and
    /// this one has not (a file is of one library and presentation, whatever the
    /// format of the structures; of several earlier layouts the newest one counts).
    /// Returns the number of files copied.
    pub fn adopt_rows(&self) -> Result<usize, String> {
        let mut copied = 0;
        for older in &self.older_families {
            let Ok(entries) = std::fs::read_dir(older.join("masters")) else {
                continue;
            };
            for path in entries.filter_map(|entry| Some(entry.ok()?.path())) {
                let Some(name) = path.file_name() else {
                    continue;
                };
                let own = self.masters.join(name);
                if path.is_file() && !own.exists() && copy_file(&path, &own)? {
                    copied += 1;
                }
            }
        }
        Ok(copied)
    }

    /// The directory of one request ([`Self::request`]); when it does not exist and
    /// an earlier layout has it, its plan and its files of points are copied first
    /// (fields and other files are not). A plan that the solver no longer takes as it
    /// is, is made again there and its points are set aside, as in any directory.
    pub fn adopt_request(&self, digest: &str, automatic: bool) -> Result<PathBuf, String> {
        let own = self.request(digest, automatic);
        if own.exists() {
            return Ok(own);
        }
        let Some(name) = own.file_name() else {
            return Ok(own);
        };
        let earlier = self
            .older_families
            .iter()
            .map(|older| older.join("requests").join(name))
            .find(|path| path.join("plan.json").is_file());
        if let Some(earlier) = earlier {
            copy_file(&earlier.join("plan.json"), &own.join("plan.json"))?;
            let points = std::fs::read_dir(earlier.join("points"));
            for path in points
                .into_iter()
                .flatten()
                .filter_map(|entry| Some(entry.ok()?.path()))
            {
                if path.extension().is_some_and(|ext| ext == "points") {
                    let Some(file) = path.file_name() else {
                        continue;
                    };
                    copy_file(&path, &own.join("points").join(file))?;
                }
            }
        }
        Ok(own)
    }

    /// The directory of one request in this layout.
    pub fn request(&self, digest: &str, automatic: bool) -> PathBuf {
        let short = digest.get(..16).unwrap_or(digest);
        self.requests.join(if automatic {
            format!("{short}-automatic")
        } else {
            short.to_owned()
        })
    }
}

/// Copy a file under a temporary name, then link it to its place (its directory is
/// made). A file that another process put there meanwhile, and may be appending to,
/// is kept: the copy is then dropped. Returns whether the copy was placed.
fn copy_file(from: &Path, to: &Path) -> Result<bool, String> {
    let fail = |error: std::io::Error| format!("{} -> {}: {error}", from.display(), to.display());
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(fail)?;
    }
    let temporary = to.with_extension(format!("copy{}", std::process::id()));
    std::fs::copy(from, &temporary).map_err(fail)?;
    let placed = match std::fs::hard_link(&temporary, to) {
        // A file system without hard links: created only if it is not there.
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(to)
            {
                Ok(mut file) => std::fs::read(&temporary)
                    .and_then(|bytes| std::io::Write::write_all(&mut file, &bytes)),
                Err(error) => Err(error),
            }
        }
        placed => placed,
    };
    let _ = std::fs::remove_file(&temporary);
    match placed {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(fail(error)),
    }
}

/// A directory removed when dropped (the fields of one call).
pub(crate) struct Scratch(pub(crate) PathBuf);

impl Scratch {
    pub(crate) fn under(directory: &Path) -> Self {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        Self(directory.join(format!(
            "fields-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        )))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An adopted file is placed only where there is none: a file that another process
    /// made meanwhile, and may be appending to, is kept as it is.
    #[test]
    fn copies_never_replace_a_file() {
        let dir = std::env::temp_dir().join(format!("sweep-data-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let from = dir.join("earlier.jsonl");
        std::fs::write(&from, "earlier rows\n").unwrap();
        let to = dir.join("own").join("rows.jsonl");
        assert!(copy_file(&from, &to).unwrap());
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "earlier rows\n");
        std::fs::write(&to, "rows appended by another process\n").unwrap();
        assert!(!copy_file(&from, &to).unwrap());
        let kept = std::fs::read_to_string(&to).unwrap();
        assert_eq!(kept, "rows appended by another process\n");
        // No temporary copy is left.
        assert_eq!(std::fs::read_dir(dir.join("own")).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
