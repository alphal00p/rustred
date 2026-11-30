//! What sweeps of one family share: zero sectors, fields and structures.

use std::collections::HashMap;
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
use super::structure::SectorStructure;

/// Where a [`SweepCache`] keeps its entries.
#[derive(Clone, Debug, Default)]
pub struct SweepCacheOptions {
    /// Structures are read from and written to this directory.
    pub structures: Option<PathBuf>,
    /// Fields are read from and written to this directory.
    pub fields: Option<PathBuf>,
    /// Fields, and the rows and push tables made of them, stay in memory (for
    /// several sweeps at one prime).
    pub keep_fields: bool,
}

/// How often a [`SweepCache`] answered from memory, from files, or not at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepCacheStatistics {
    pub fields_from_memory: usize,
    pub fields_from_files: usize,
    pub fields_generated: usize,
}

/// The point's kinematics (prime included), sector and degree.
type FieldKey = (u64, u64, usize);

/// The largest powers of a sweep and the margins of its boxes.
type Bounds = (Vec<i16>, Vec<i16>);

/// What the rows and the pushes of a sector depend on.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct TableKey {
    /// The point's kinematics (prime included).
    pub(super) kinematics: u64,
    pub(super) mask: u64,
    pub(super) dotted: Vec<(usize, usize)>,
    pub(super) cut: Vec<usize>,
    /// Whether terms in vanishing sectors are left out.
    pub(super) filtered: bool,
    pub(super) bounds: Bounds,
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
/// A cache is of one family: the caller must not share it between families
/// with the same slots (fields of another family are refused, structures only
/// by the replay's checks).
pub struct SweepCache {
    options: SweepCacheOptions,
    router: IdentityRouter,
    fields: Mutex<HashMap<FieldKey, Arc<TangentFields>>>,
    structures: Mutex<HashMap<String, Arc<SectorStructure>>>,
    tables: Mutex<HashMap<TableKey, Arc<SectorTables>>>,
    shapes: Mutex<HashMap<Bounds, Arc<SweepShape>>>,
    from_memory: AtomicUsize,
    from_files: AtomicUsize,
    generated: AtomicUsize,
}

impl SweepCache {
    pub fn new(family: &IntegralFamily, options: SweepCacheOptions) -> Result<Self, SolverError> {
        for dir in [&options.structures, &options.fields].into_iter().flatten() {
            std::fs::create_dir_all(dir).map_err(|error| {
                SolverError::InvalidInput(format!("directory {}: {error}", dir.display()))
            })?;
        }
        Ok(Self {
            options,
            router: IdentityRouter::new(family)?,
            fields: Mutex::new(HashMap::new()),
            structures: Mutex::new(HashMap::new()),
            tables: Mutex::new(HashMap::new()),
            shapes: Mutex::new(HashMap::new()),
            from_memory: AtomicUsize::new(0),
            from_files: AtomicUsize::new(0),
            generated: AtomicUsize::new(0),
        })
    }

    pub fn statistics(&self) -> SweepCacheStatistics {
        SweepCacheStatistics {
            fields_from_memory: self.from_memory.load(Ordering::Relaxed),
            fields_from_files: self.from_files.load(Ordering::Relaxed),
            fields_generated: self.generated.load(Ordering::Relaxed),
        }
    }

    /// Forget the fields in memory and what was made of them (before the sweeps
    /// of another prime).
    pub fn forget_fields(&self) {
        self.fields.lock().expect("field cache").clear();
        self.tables.lock().expect("tables").clear();
    }

    /// The shape of the sweeps with these largest powers and margins.
    pub(super) fn shape(
        &self,
        slots: usize,
        largest: &[i16],
        margins: &[i16],
    ) -> Result<Arc<SweepShape>, SolverError> {
        let key = (largest.to_vec(), margins.to_vec());
        let mut shapes = self.shapes.lock().expect("shapes");
        if let Some(shape) = shapes.get(&key) {
            return Ok(shape.clone());
        }
        let shape = Arc::new(SweepShape::new(slots, largest, margins)?);
        shapes.insert(key, shape.clone());
        Ok(shape)
    }

    /// The rows and push targets of a box.
    pub(super) fn tables(
        &self,
        key: TableKey,
        point: &SweepPoint,
        fields: &TangentFields,
        bx: &SectorBox,
        shape: &Arc<SweepShape>,
        zero: IsZero<'_>,
    ) -> Result<Arc<SectorTables>, SolverError> {
        if let Some(tables) = self.tables.lock().expect("tables").get(&key) {
            return Ok(tables.clone());
        }
        let zero = key.filtered.then_some(zero);
        let templates = Templates::new(point.arith(), fields, bx, &key.cut, zero)?;
        let plan = PushPlan::new(bx, &templates.pinches, templates.cut_dotted, shape, zero)?;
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

    /// The fields of a sector at a degree: from memory, a file, or generated
    /// (and stored). A sector without a field of this degree gives a set
    /// without actions.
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
        let path = self.field_file(point.prime(), mask, degree);
        let stored = match &path {
            Some(path) => read_if_present(path)?,
            None => None,
        };
        let fields = match stored {
            Some(bytes) => {
                self.from_files.fetch_add(1, Ordering::Relaxed);
                TangentFields::from_bytes(&bytes, family, point, lines, degree)?
            }
            None => {
                self.generated.fetch_add(1, Ordering::Relaxed);
                let fields = TangentFields::generate_here(family, point, lines, degree)?;
                if let Some(path) = &path {
                    write_atomic(path, &fields.to_bytes(point)?)?;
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

    /// A structure by name: from memory or its file.
    pub(super) fn structure(
        &self,
        name: &str,
    ) -> Result<Option<Arc<SectorStructure>>, SolverError> {
        if let Some(structure) = self.structures.lock().expect("structures").get(name) {
            return Ok(Some(structure.clone()));
        }
        let Some(dir) = &self.options.structures else {
            return Ok(None);
        };
        let Some(bytes) = read_if_present(&dir.join(name))? else {
            return Ok(None);
        };
        let structure = Arc::new(SectorStructure::from_bytes(&bytes)?);
        self.structures
            .lock()
            .expect("structures")
            .insert(name.to_string(), structure.clone());
        Ok(Some(structure))
    }

    /// Keep a learned structure (replacing one of a smaller box).
    pub(super) fn keep_structure(
        &self,
        name: &str,
        structure: SectorStructure,
    ) -> Result<(), SolverError> {
        if let Some(dir) = &self.options.structures {
            write_atomic(&dir.join(name), &structure.to_bytes()?)?;
        }
        self.structures
            .lock()
            .expect("structures")
            .insert(name.to_string(), Arc::new(structure));
        Ok(())
    }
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
