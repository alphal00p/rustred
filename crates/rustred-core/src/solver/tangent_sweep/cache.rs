//! What sweeps of one family share: zero sectors, fields and structures.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::family::IntegralFamily;

use super::super::SolverError;
use super::super::sector_box::IdentityRouter;
use super::boxes::SectorBox;
use super::fields::{TANGENT_FIELDS_VERSION, TangentFields};
use super::flat::SweepShape;
use super::local::PushPlan;
use super::point::SweepPoint;
use super::rows::{IsZero, Templates};
use super::structure::{ReplayRefusal, SectorStructure};
use super::sweep::{FIELD_DEGREES, family_fingerprint};

/// Where a [`SweepCache`] keeps its entries.
#[derive(Clone, Debug, Default)]
pub struct SweepCacheOptions {
    /// Structures are read from and written to this directory. A file of a sector
    /// and its dotted lines is named after them and the degree of its box, so the
    /// structures of several boxes are there side by side.
    pub structures: Option<PathBuf>,
    /// Further directories from which structures are read: shipped ones, those of
    /// another layout.
    pub more_structures: Vec<PathBuf>,
    /// Fields are read from and written to this directory.
    pub fields: Option<PathBuf>,
    /// Fields, and the rows and push tables made of them, stay in memory (for
    /// several sweeps at one prime). Without, the cache keeps the encoded fields
    /// in memory up to a number of bytes ([`SweepCache::with_encoded_field_bytes`],
    /// by default [`default_encoded_field_bytes`]), and about as many bytes of the
    /// fields that prefetch jobs made for sectors that have not taken them yet.
    pub keep_fields: bool,
}

/// The variable that sets the default bytes of the encoded fields a cache keeps in
/// memory when it does not keep the fields: GiB, `0` for none.
pub const ENCODED_FIELDS_VARIABLE: &str = "RUSTRED_SWEEP_FIELD_CACHE_GIB";

/// The default bytes of the encoded fields that a cache without kept fields keeps in
/// memory: [`ENCODED_FIELDS_VARIABLE`] in GiB, else 4 GiB (all fields of the
/// largest six-loop sweeps measured fit: s6m 1.12 GB).
pub fn default_encoded_field_bytes() -> usize {
    let gib = std::env::var(ENCODED_FIELDS_VARIABLE)
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|gib| gib.is_finite() && *gib >= 0.0)
        .unwrap_or(4.0);
    (gib * (1u64 << 30) as f64) as usize
}

/// How often a [`SweepCache`] answered from memory, from files, or not at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepCacheStatistics {
    pub fields_from_memory: usize,
    pub fields_from_files: usize,
    pub fields_generated: usize,
    /// Fields decoded from the encoded fields in memory (a cache that does not
    /// keep the fields).
    pub fields_from_encoded: usize,
    /// Sectors whose fields a prefetch job made or read ahead of their level, and
    /// sectors that waited for such a job (`super::prefetch`).
    pub fields_prefetched: usize,
    pub prefetch_waits: usize,
    /// Sectors that took the fields a prefetch job made for them (decoded once).
    pub fields_handed: usize,
    /// Bytes of the encoded fields in memory.
    pub encoded_field_bytes: usize,
    /// Bytes of the fields that prefetch jobs made and no sector took yet (none
    /// after a sweep).
    pub handed_field_bytes: usize,
}

/// The point's kinematics (prime included), sector and degree.
type FieldKey = (u64, u64, usize);

/// What the rows and the pushes of a sector depend on.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct TableKey {
    /// The point's kinematics (prime included).
    pub(super) kinematics: u64,
    pub(super) mask: u64,
    /// Degree of the fields.
    pub(super) degree: usize,
    pub(super) dotted: Vec<(usize, usize)>,
    pub(super) cut: Vec<usize>,
    /// Whether terms in vanishing sectors are left out.
    pub(super) filtered: bool,
}

/// The rows of a sector (without the dimension) and the targets of its pushes.
pub(super) struct SectorTables {
    pub(super) templates: Templates,
    pub(super) plan: PushPlan,
}

/// The sectors, fields and structures that sweeps of one family share.
///
/// - The fields of a sector do not depend on the dimension: one entry serves
///   every value of it at one prime and one set of values of the family's other
///   parameters. Fields that are read from a file are applied to every line of
///   the sector again.
/// - The structure of a sector depends on neither (up to unlucky points, which
///   a replay refuses).
///
/// A cache is of one family: fields and structures of another one are refused
/// (structures of format 1, which do not name their family, only by the replay's
/// checks).
pub struct SweepCache {
    options: SweepCacheOptions,
    router: IdentityRouter,
    family: u64,
    fields: Mutex<HashMap<FieldKey, Arc<TangentFields>>>,
    encoded: Mutex<EncodedFields>,
    handed: Mutex<HandedFields>,
    structures: Mutex<Structures>,
    tables: Mutex<HashMap<TableKey, Arc<SectorTables>>>,
    shape: Arc<SweepShape>,
    from_memory: AtomicUsize,
    from_files: AtomicUsize,
    generated: AtomicUsize,
    from_encoded: AtomicUsize,
    prefetched: AtomicUsize,
    prefetch_waits: AtomicUsize,
    handed_taken: AtomicUsize,
}

/// The encoded fields that a cache without kept fields keeps in memory, up to a
/// number of bytes: only bytes it made itself or read and checked, which are read
/// again without the check ([`TangentFields::from_verified_bytes`]). The first ones
/// stay (a sweep passes the sectors in a cycle, where the most recent ones are the
/// last to come again).
#[derive(Default)]
struct EncodedFields {
    bytes: HashMap<FieldKey, Arc<Vec<u8>>>,
    total: usize,
    budget: usize,
}

impl EncodedFields {
    fn has_room(&self) -> bool {
        self.total < self.budget
    }

    fn keep(&mut self, key: FieldKey, bytes: Vec<u8>) {
        if self.total + bytes.len() <= self.budget && !self.bytes.contains_key(&key) {
            self.total += bytes.len();
            self.bytes.insert(key, Arc::new(bytes));
        }
    }
}

/// The fields that prefetch jobs made for sectors that have not taken them yet
/// (`super::prefetch`), by kinematics and sector, with their bytes: a job hands its
/// fields over while the total is below the budget (so the last one may pass it), and
/// the sector takes them once, decoded, without a load of its own.
#[derive(Default)]
struct HandedFields {
    fields: HashMap<(u64, u64), (Arc<TangentFields>, usize)>,
    total: usize,
    budget: usize,
}

impl HandedFields {
    fn has_room(&self) -> bool {
        self.total < self.budget
    }
}

/// What a prefetch job does with the fields of a sector ([`SweepCache::prefetch_use`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PrefetchUse {
    /// The cache keeps the fields in memory, where the sector finds them.
    Kept,
    /// The job hands the decoded fields to the sector ([`SweepCache::hand`]).
    Handed,
    /// The fields have no file yet: the job writes it, and the sector reads it.
    Written,
}

impl SweepCache {
    pub fn new(family: &IntegralFamily, options: SweepCacheOptions) -> Result<Self, SolverError> {
        for dir in [&options.structures, &options.fields].into_iter().flatten() {
            std::fs::create_dir_all(dir).map_err(|error| {
                SolverError::InvalidInput(format!("directory {}: {error}", dir.display()))
            })?;
        }
        let budget = if options.keep_fields {
            0
        } else {
            default_encoded_field_bytes()
        };
        Ok(Self {
            structures: Mutex::new(Structures::of(&options)),
            options,
            router: IdentityRouter::new(family)?,
            family: family_number(family),
            encoded: Mutex::new(EncodedFields {
                budget,
                ..EncodedFields::default()
            }),
            handed: Mutex::new(HandedFields {
                budget,
                ..HandedFields::default()
            }),
            fields: Mutex::new(HashMap::new()),
            tables: Mutex::new(HashMap::new()),
            shape: Arc::new(SweepShape::new(family.denominator_count())),
            from_memory: AtomicUsize::new(0),
            from_files: AtomicUsize::new(0),
            generated: AtomicUsize::new(0),
            from_encoded: AtomicUsize::new(0),
            prefetched: AtomicUsize::new(0),
            prefetch_waits: AtomicUsize::new(0),
            handed_taken: AtomicUsize::new(0),
        })
    }

    /// At most `bytes` of encoded fields in memory, and about as many of the fields
    /// that prefetch jobs hand to their sectors (none with kept fields, which are in
    /// memory themselves; `0`: none).
    pub fn with_encoded_field_bytes(self, bytes: usize) -> Self {
        let budget = if self.options.keep_fields { 0 } else { bytes };
        self.encoded.lock().expect("encoded fields").budget = budget;
        self.handed.lock().expect("handed fields").budget = budget;
        self
    }

    /// What a prefetch job for the fields of a sector does with them
    /// (`super::prefetch`): kept fields stay in memory; else the job hands the
    /// decoded fields to the sector while the handed fields have room, or writes
    /// their file when there is none yet. `None` (the job is skipped) for fields that
    /// are a file already with no room to hand them over: the job would read the
    /// file only for the sector to read it again.
    pub(super) fn prefetch_use(&self, point: &SweepPoint, mask: u64) -> Option<PrefetchUse> {
        if self.options.keep_fields {
            Some(PrefetchUse::Kept)
        } else if self.handed.lock().expect("handed fields").has_room() {
            Some(PrefetchUse::Handed)
        } else if self
            .field_file(point.prime(), mask, *FIELD_DEGREES.start())
            .is_some_and(|path| !path.exists())
        {
            Some(PrefetchUse::Written)
        } else {
            None
        }
    }

    /// Hand the fields that a prefetch job made to the sector of `mask`.
    pub(super) fn hand(&self, point: &SweepPoint, mask: u64, fields: Arc<TangentFields>) {
        let bytes = fields.heap_bytes();
        let mut handed = self.handed.lock().expect("handed fields");
        if let Some((_, old)) = handed
            .fields
            .insert((point.kinematics(), mask), (fields, bytes))
        {
            handed.total -= old;
        }
        handed.total += bytes;
    }

    /// The fields that a prefetch job handed to the sector of `mask`, once.
    pub(super) fn take_handed(&self, point: &SweepPoint, mask: u64) -> Option<Arc<TangentFields>> {
        let mut handed = self.handed.lock().expect("handed fields");
        let (fields, bytes) = handed.fields.remove(&(point.kinematics(), mask))?;
        handed.total -= bytes;
        drop(handed);
        self.handed_taken.fetch_add(1, Ordering::Relaxed);
        Some(fields)
    }

    /// Drop the handed fields of the point's kinematics that no sector took (after
    /// its sweep).
    pub(super) fn drop_handed(&self, point: &SweepPoint) {
        let kinematics = point.kinematics();
        let mut handed = self.handed.lock().expect("handed fields");
        let HandedFields { fields, total, .. } = &mut *handed;
        fields.retain(|&(own, _), (_, bytes)| {
            if own == kinematics {
                *total -= *bytes;
            }
            own != kinematics
        });
    }

    /// Count a sector whose fields a prefetch job made, or one that waited for it.
    pub(super) fn count_prefetch(&self, made: bool, waited: bool) {
        self.prefetched
            .fetch_add(usize::from(made), Ordering::Relaxed);
        self.prefetch_waits
            .fetch_add(usize::from(waited), Ordering::Relaxed);
    }

    pub fn statistics(&self) -> SweepCacheStatistics {
        SweepCacheStatistics {
            fields_from_memory: self.from_memory.load(Ordering::Relaxed),
            fields_from_files: self.from_files.load(Ordering::Relaxed),
            fields_generated: self.generated.load(Ordering::Relaxed),
            fields_from_encoded: self.from_encoded.load(Ordering::Relaxed),
            fields_prefetched: self.prefetched.load(Ordering::Relaxed),
            prefetch_waits: self.prefetch_waits.load(Ordering::Relaxed),
            fields_handed: self.handed_taken.load(Ordering::Relaxed),
            encoded_field_bytes: self.encoded.lock().expect("encoded fields").total,
            handed_field_bytes: self.handed.lock().expect("handed fields").total,
        }
    }

    /// The number of the family that its structures carry: of the derivative table of
    /// its denominators, with fixed numbers for the parameters. 0 for a family that
    /// has none (the sweep does not take it).
    pub fn family(&self) -> u64 {
        self.family
    }

    /// Forget the fields in memory and what was made of them (before the sweeps
    /// of another prime).
    pub fn forget_fields(&self) {
        self.fields.lock().expect("field cache").clear();
        let mut encoded = self.encoded.lock().expect("encoded fields");
        encoded.bytes.clear();
        encoded.total = 0;
        drop(encoded);
        let mut handed = self.handed.lock().expect("handed fields");
        handed.fields.clear();
        handed.total = 0;
        drop(handed);
        self.tables.lock().expect("tables").clear();
    }

    /// The layouts of the family's sectors.
    pub(super) fn shape(&self) -> &Arc<SweepShape> {
        &self.shape
    }

    /// The rows and push targets of a box.
    pub(super) fn tables(
        &self,
        key: TableKey,
        point: &SweepPoint,
        fields: &TangentFields,
        bx: &SectorBox,
        zero: IsZero<'_>,
    ) -> Result<Arc<SectorTables>, SolverError> {
        if let Some(tables) = self.tables.lock().expect("tables").get(&key) {
            return Ok(tables.clone());
        }
        let zero = key.filtered.then_some(zero);
        let templates = Templates::new(point.arith(), fields, bx, &key.cut, zero)?;
        let plan = PushPlan::new(
            bx,
            &templates.pinches,
            templates.cut_dotted,
            &self.shape,
            zero,
        )?;
        let tables = Arc::new(SectorTables { templates, plan });
        if self.options.keep_fields {
            self.tables
                .lock()
                .expect("tables")
                .insert(key, tables.clone());
        }
        Ok(tables)
    }

    /// Whether the integrals of a sector vanish.
    pub(super) fn is_zero(&self, mask: u64) -> Result<bool, SolverError> {
        self.router.is_zero_bits(mask)
    }

    /// The file of the fields of a sector.
    fn field_file(&self, prime: u64, mask: u64, degree: usize) -> Option<PathBuf> {
        self.options.fields.as_ref().map(|dir| {
            dir.join(format!(
                "fields-{TANGENT_FIELDS_VERSION}-{prime}-{degree}-{mask:x}.fields"
            ))
        })
    }

    /// Make sure that the fields of a sector are kept, or stored.
    pub(super) fn prepare(
        &self,
        family: &IntegralFamily,
        point: &SweepPoint,
        lines: &[usize],
        degrees: std::ops::RangeInclusive<usize>,
    ) -> Result<(), SolverError> {
        let mask = lines.iter().fold(0u64, |mask, &line| mask | 1 << line);
        for degree in degrees {
            let stored = match self.field_file(point.prime(), mask, degree) {
                Some(path) if !self.options.keep_fields => {
                    read_if_present(&path)?.and_then(|bytes| TangentFields::stored_count(&bytes))
                }
                _ => None,
            };
            let count = match stored {
                Some(count) => count,
                None => self.fields(family, point, lines, degree)?.action_rank(),
            };
            if count > 0 {
                break;
            }
        }
        Ok(())
    }

    /// The fields of a sector at a degree: from memory (kept, or encoded), a file,
    /// or generated (and stored). A sector without a field of this degree gives a
    /// set without actions.
    pub(super) fn fields(
        &self,
        family: &IntegralFamily,
        point: &SweepPoint,
        lines: &[usize],
        degree: usize,
    ) -> Result<Arc<TangentFields>, SolverError> {
        let mask = lines.iter().fold(0u64, |mask, &line| mask | 1 << line);
        let key: FieldKey = (point.kinematics(), mask, degree);
        if let Some(fields) = self.fields.lock().expect("field cache").get(&key) {
            self.from_memory.fetch_add(1, Ordering::Relaxed);
            return Ok(fields.clone());
        }
        let encoded = self
            .encoded
            .lock()
            .expect("encoded fields")
            .bytes
            .get(&key)
            .cloned();
        if let Some(bytes) = encoded {
            self.from_encoded.fetch_add(1, Ordering::Relaxed);
            return Ok(Arc::new(TangentFields::from_verified_bytes(
                &bytes, family, point, lines, degree,
            )?));
        }
        let path = self.field_file(point.prime(), mask, degree);
        let stored = match &path {
            Some(path) => read_if_present(path)?,
            None => None,
        };
        let fields = match stored {
            Some(bytes) => {
                self.from_files.fetch_add(1, Ordering::Relaxed);
                let fields = TangentFields::from_bytes(&bytes, family, point, lines, degree)?;
                self.keep_encoded(key, bytes);
                fields
            }
            None => {
                self.generated.fetch_add(1, Ordering::Relaxed);
                let below = degree
                    .checked_sub(1)
                    .filter(|below| FIELD_DEGREES.contains(below));
                let fields = match below {
                    Some(below) => {
                        let lower = self.fields(family, point, lines, below)?;
                        TangentFields::generate_above(family, point, &lower)?
                    }
                    None => TangentFields::generate_here(family, point, lines, degree)?,
                };
                let room = self.encoded.lock().expect("encoded fields").has_room();
                if path.is_some() || room {
                    let bytes = fields.to_bytes(point)?;
                    if let Some(path) = &path {
                        write_atomic(path, &bytes)?;
                    }
                    self.keep_encoded(key, bytes);
                }
                fields
            }
        };
        let fields = Arc::new(fields);
        if self.options.keep_fields {
            self.fields
                .lock()
                .expect("field cache")
                .insert(key, fields.clone());
        }
        Ok(fields)
    }

    /// Keep encoded fields that this process made or checked, while there is room.
    fn keep_encoded(&self, key: FieldKey, bytes: Vec<u8>) {
        self.encoded
            .lock()
            .expect("encoded fields")
            .keep(key, bytes);
    }

    /// The structure of the smallest box of at least `rank` of a sector and its dotted
    /// lines (`stem`: the class and the name without the degree), from memory or its
    /// file. A structure of another family is an error of a refused replay.
    pub(super) fn structure(
        &self,
        stem: &str,
        rank: usize,
    ) -> Result<Option<Arc<SectorStructure>>, SolverError> {
        find_structure(&self.structures, stem, rank, |path| {
            self.read_structure(path)
        })
    }

    /// A structure from its file; `None` when it is gone.
    fn read_structure(&self, path: &Path) -> Result<Option<Arc<SectorStructure>>, SolverError> {
        let Some(bytes) = read_if_present(path)? else {
            return Ok(None);
        };
        let structure = SectorStructure::from_bytes(&bytes)
            .map_err(|error| SolverError::InvalidInput(format!("{}: {error}", path.display())))?;
        if structure.family != 0 && structure.family != self.family {
            return Err(ReplayRefusal::Mismatch.error(format!(
                "{}: the structure of another family",
                path.display()
            )));
        }
        Ok(Some(Arc::new(structure)))
    }

    /// Keep a learned structure, beside those of other boxes; one of the same box is
    /// replaced.
    pub(super) fn keep_structure(
        &self,
        stem: &str,
        mut structure: SectorStructure,
    ) -> Result<Arc<SectorStructure>, SolverError> {
        structure.family = self.family;
        let rank = structure.rank as usize;
        if let Some(dir) = &self.options.structures {
            let name = structure_file(stem, rank);
            write_atomic(&dir.join(name), &structure.to_bytes()?)?;
        }
        let structure = Arc::new(structure);
        let mut known = self.structures.lock().expect("structures");
        let sector = known.sectors.entry(stem.to_string()).or_default();
        sector.ranks.insert(rank, Known::Read(structure.clone()));
        Ok(structure)
    }

    /// Forget a structure that a replay refused (its file stays until another one of
    /// the same box is kept).
    pub(super) fn forget_structure(&self, stem: &str, rank: usize) {
        let mut known = self.structures.lock().expect("structures");
        if let Some(sector) = known.sectors.get_mut(stem) {
            sector.ranks.remove(&rank);
        }
    }
}

/// The structure of the smallest box of at least `rank` of a sector and its dotted
/// lines, from memory or read by `read` from its file (`None` when the file is gone).
///
/// The files are read without the lock. The entry of a file stays known until what
/// was read from it is in memory, so that a thread asking meanwhile reads the file
/// as well instead of finding nothing; and only the entry of the file that was read
/// is replaced, never a structure that another thread kept meanwhile.
fn find_structure(
    structures: &Mutex<Structures>,
    stem: &str,
    rank: usize,
    read: impl Fn(&Path) -> Result<Option<Arc<SectorStructure>>, SolverError>,
) -> Result<Option<Arc<SectorStructure>>, SolverError> {
    loop {
        // The smallest one that is known, in memory or by the name of its file; else a
        // file of the old name, whose degree is not known before it is read.
        let (named, path) = {
            let known = structures.lock().expect("structures");
            let sector = known.sectors.get(stem);
            match sector.and_then(|sector| sector.ranks.range(rank..).next()) {
                Some((_, Known::Read(structure))) => return Ok(Some(structure.clone())),
                Some((&named, Known::File(path))) => (Some(named), path.clone()),
                None => match sector.and_then(|sector| sector.old.clone()) {
                    Some(path) => (None, path),
                    None => return Ok(None),
                },
            }
        };
        let structure = read(&path)?;
        let mut known = structures.lock().expect("structures");
        let sector = known.sectors.entry(stem.to_string()).or_default();
        let unchanged = match named {
            Some(named) => {
                matches!(sector.ranks.get(&named), Some(Known::File(file)) if *file == path)
            }
            None => sector.old.as_ref() == Some(&path),
        };
        if !unchanged {
            // Another thread read this file, or kept or forgot a structure: look again.
            continue;
        }
        match named {
            Some(named) => {
                sector.ranks.remove(&named);
            }
            None => sector.old = None,
        }
        if let Some(structure) = structure {
            let own = structure.rank as usize;
            sector.ranks.entry(own).or_insert(Known::Read(structure));
        }
    }
}

/// The file of the structure of a box.
fn structure_file(stem: &str, rank: usize) -> String {
    format!("{stem}.r{rank}.structure")
}

/// The structures that are known: in memory, or the names of their files.
#[derive(Default)]
struct Structures {
    sectors: HashMap<String, Sector>,
}

/// Those of a sector and its dotted lines, by the degree of the box.
#[derive(Default)]
struct Sector {
    ranks: BTreeMap<usize, Known>,
    /// A file without the degree in its name.
    old: Option<PathBuf>,
}

#[derive(Clone)]
enum Known {
    Read(Arc<SectorStructure>),
    File(PathBuf),
}

impl Structures {
    /// The files of the directories of a cache; those of its own directory first.
    fn of(options: &SweepCacheOptions) -> Self {
        let mut known = Self::default();
        for dir in options.structures.iter().chain(&options.more_structures) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for path in entries.filter_map(|entry| Some(entry.ok()?.path())) {
                let Some(stem) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_suffix(".structure"))
                else {
                    continue;
                };
                let ranked = stem
                    .rsplit_once(".r")
                    .and_then(|(stem, rank)| Some((stem.to_string(), rank.parse::<usize>().ok()?)));
                match ranked {
                    Some((stem, rank)) => {
                        let sector = known.sectors.entry(stem).or_default();
                        sector.ranks.entry(rank).or_insert(Known::File(path));
                    }
                    None => {
                        let sector = known.sectors.entry(stem.to_string()).or_default();
                        sector.old.get_or_insert(path);
                    }
                }
            }
        }
        known
    }
}

/// The number of a family, with fixed numbers for its parameters at a fixed prime.
fn family_number(family: &IntegralFamily) -> u64 {
    const PRIME: u64 = (1 << 61) - 1;
    let values: Vec<(String, u64)> = family
        .coefficient_context()
        .parameter_names()
        .iter()
        .map(|name| {
            let hash = blake3::hash(name.as_bytes());
            let mut value = [0u8; 8];
            value.copy_from_slice(&hash.as_bytes()[..8]);
            (name.clone(), u64::from_le_bytes(value) % PRIME)
        })
        .collect();
    let values: Vec<(&str, u64)> = values
        .iter()
        .map(|(name, value)| (name.as_str(), *value))
        .collect();
    SweepPoint::new(family, PRIME, &values)
        .and_then(|point| family_fingerprint(family, &point))
        .map_or(0, |number| number.max(1))
}

fn read_if_present(path: &Path) -> Result<Option<Vec<u8>>, SolverError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(SolverError::InvalidInput(format!(
            "{}: {error}",
            path.display()
        ))),
    }
}

/// Write bytes under a temporary name, then rename.
pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SolverError> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let temporary = path.with_extension(format!(
        "tmp{}-{}",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&temporary, bytes)
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|error| SolverError::InvalidInput(format!("{}: {error}", path.display())))
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::time::Duration;

    use super::super::boxes::MAX_DOTTED;
    use super::super::structure::{SECTOR_STRUCTURE_VERSION, StructureRules};
    use super::*;

    fn record(rank: u32) -> SectorStructure {
        SectorStructure {
            version: SECTOR_STRUCTURE_VERSION,
            slots: 3,
            lines: vec![0, 1, 2],
            dotted: Vec::new(),
            states: vec![[1; MAX_DOTTED]],
            rank,
            field_degree: 2,
            field_sizes: Vec::new(),
            levels: Vec::new(),
            free: Vec::new(),
            parameters: 0,
            late: 0,
            family: 0,
            rules: StructureRules::PRESENT,
            chosen: Default::default(),
            field_ids: Vec::new(),
            notes: BTreeMap::new(),
        }
    }

    /// Reads as the cache does, slowly enough for other threads to ask meanwhile.
    fn slow_read(path: &Path) -> Result<Option<Arc<SectorStructure>>, SolverError> {
        std::thread::sleep(Duration::from_millis(5));
        let Some(bytes) = read_if_present(path)? else {
            return Ok(None);
        };
        Ok(Some(Arc::new(SectorStructure::from_bytes(&bytes)?)))
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tangent-cache-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn options(dir: &Path) -> SweepCacheOptions {
        SweepCacheOptions {
            structures: Some(dir.to_path_buf()),
            ..Default::default()
        }
    }

    #[test]
    fn threads_asking_at_once_all_find_the_structure_of_a_file() {
        let dir = scratch("threads");
        // A file of the old name, whose degree is not in it, and one of the new name.
        let old = dir.join("sector-7.structure");
        std::fs::write(&old, record(3).to_bytes().unwrap()).unwrap();
        let named = dir.join(structure_file("sector-b", 4));
        std::fs::write(&named, record(4).to_bytes().unwrap()).unwrap();
        let threads = 8;
        for round in 0..20 {
            let structures = Mutex::new(Structures::of(&options(&dir)));
            let start = Barrier::new(threads);
            std::thread::scope(|scope| {
                let asking: Vec<_> = (0..threads)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            let old = find_structure(&structures, "sector-7", 2, slow_read);
                            let named = find_structure(&structures, "sector-b", 4, slow_read);
                            (old.unwrap().map(|s| s.rank), named.unwrap().map(|s| s.rank))
                        })
                    })
                    .collect();
                for thread in asking {
                    assert_eq!(thread.join().unwrap(), (Some(3), Some(4)), "round {round}");
                }
            });
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_smallest_box_that_holds_the_rank_is_taken() {
        let dir = scratch("smallest");
        for rank in [3, 5] {
            let path = dir.join(structure_file("sector-c", rank));
            std::fs::write(&path, record(rank as u32).to_bytes().unwrap()).unwrap();
        }
        let structures = Mutex::new(Structures::of(&options(&dir)));
        let rank = |asked| {
            let found = find_structure(&structures, "sector-c", asked, slow_read).unwrap();
            found.map(|s| s.rank)
        };
        assert_eq!(rank(4), Some(5));
        assert_eq!(rank(2), Some(3));
        assert_eq!(rank(6), None);
        assert_eq!(rank(1), Some(3));
        // A file that is gone gives nothing and is forgotten.
        let gone = dir.join(structure_file("sector-d", 2));
        std::fs::write(&gone, record(2).to_bytes().unwrap()).unwrap();
        let structures = Mutex::new(Structures::of(&options(&dir)));
        std::fs::remove_file(&gone).unwrap();
        assert!(
            find_structure(&structures, "sector-d", 2, slow_read)
                .unwrap()
                .is_none()
        );
        assert!(
            structures.lock().unwrap().sectors["sector-d"]
                .ranks
                .is_empty()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_structure_kept_while_its_file_is_read_stays() {
        let dir = scratch("kept");
        let path = dir.join(structure_file("sector-e", 3));
        std::fs::write(&path, record(3).to_bytes().unwrap()).unwrap();
        let structures = Mutex::new(Structures::of(&options(&dir)));
        let learned = Arc::new(SectorStructure {
            late: 9,
            ..record(3)
        });
        // Another thread keeps a structure of the same box while the file is read.
        let read = |path: &Path| {
            let mut known = structures.lock().unwrap();
            let sector = known.sectors.get_mut("sector-e").unwrap();
            sector.ranks.insert(3, Known::Read(learned.clone()));
            drop(known);
            slow_read(path)
        };
        let found = find_structure(&structures, "sector-e", 2, read).unwrap();
        assert_eq!(found.map(|s| s.late), Some(9));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
