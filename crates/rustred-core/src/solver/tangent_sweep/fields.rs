//! Vector fields tangent to the lines of a sector.
//!
//! A field is `V = sum f_{i v}(x) v . d/dk_i` with `f` homogeneous of one
//! degree in the coordinates (see [`super::geometry`]). It is tangent to the
//! line `x_j` when `V(x_j) = x_j C_j`. The integration-by-parts relation of a
//! field tangent to every line of a sector never raises the power of any of
//! these lines:
//!
//! `0 = int [d D + E - sum_{j line} a_j C_j + sum_{k numerator} n_k V(x_k)/x_k]`
//!
//! times the integrand, with `D = sum_i f_{i k_i}` and `E` the derivative
//! part of the divergence. Fields do not depend on the dimension.

use std::cell::Cell;

use rayon::prelude::*;

use rand::{Rng, SeedableRng, rngs::StdRng};
use serde::{Deserialize, Serialize};

use crate::family::IntegralFamily;

use super::super::SolverError;
use super::geometry::Geometry;
use super::monomials::{Exponents, Monomials};
use super::point::{Arith, Fe, SweepPoint};
use super::threads::with_threads;

/// Version of the meaning and the order of a generated field set.
pub const TANGENT_FIELDS_VERSION: u32 = 1;

/// Seed of the evaluation points of the independence tests.
const POINT_SEED: u64 = 0x5441_4e47;

/// A polynomial as `(monomial position, coefficient)` terms.
pub(crate) type Polynomial = Vec<(u32, Fe)>;

thread_local! {
    /// Whether the parallel loops of the fields run unsplit on this thread
    /// ([`sequentially`]).
    static SEQUENTIAL: Cell<bool> = const { Cell::new(false) };
}

/// Run `work` with the parallel loops of the fields unsplit on this thread: none
/// of them forks or waits for another job (a prefetch job, `super::prefetch`, whose
/// worker must never run a task of a level nested on top of it).
pub(super) fn sequentially<T>(work: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            SEQUENTIAL.with(|flag| flag.set(self.0));
        }
    }
    let _restore = Restore(SEQUENTIAL.with(|flag| flag.replace(true)));
    work()
}

/// The least length of a piece of a parallel loop of the fields: all of it on a
/// thread that runs [`sequentially`] (no fork, no join), else any.
fn min_len() -> usize {
    if SEQUENTIAL.with(Cell::get) {
        usize::MAX
    } else {
        1
    }
}

/// The action of one field: what its relations need.
#[derive(Clone)]
pub(crate) struct FieldAction {
    /// Number of component monomials of the field.
    pub(crate) components: usize,
    /// `D`, of the field's degree: the coefficient of the dimension.
    pub(crate) dimension: Polynomial,
    /// `E`, of the field's degree.
    pub(crate) divergence: Polynomial,
    /// `V(x_c)` per denominator, one degree higher.
    pub(crate) derivatives: Vec<Polynomial>,
}

/// Options of [`TangentFields::generate`].
#[derive(Clone, Copy, Debug)]
pub struct TangentOptions {
    /// Degree of the field components in the coordinates (1 to 3 in
    /// practice).
    pub degree: usize,
    /// Threads of the kernel extraction and of the checks. The result does
    /// not depend on it.
    pub workers: usize,
}

/// The tangent fields of one sector at one point and degree.
///
/// Only the fields that act independently are kept
/// ([`Self::action_rank`] of [`Self::nullity`]).
#[derive(Clone)]
pub struct TangentFields {
    lines: Vec<usize>,
    degree: usize,
    denominators: usize,
    unknowns: usize,
    constraints: usize,
    nullity: usize,
    prime: u64,
    pub(crate) actions: Vec<FieldAction>,
    /// The components of the kept fields: `(column, value)` with
    /// `column = monomial * components + component`, for checks that must not
    /// use [`Self::actions`].
    pub(crate) components: Vec<Vec<(u32, Fe)>>,
}

/// The stored form of [`TangentFields`]: the components of the kept fields and
/// the counts. The actions are derived again when it is read.
#[derive(Serialize, Deserialize)]
struct StoredFields {
    version: u32,
    prime: u64,
    lines: Vec<u32>,
    degree: u32,
    denominators: u32,
    unknowns: u64,
    constraints: u64,
    nullity: u64,
    /// `(column, canonical residue)` per field.
    components: Vec<Vec<(u32, u64)>>,
}

/// The quotient of the fields of a sector by products `x_j W` with fields `W`
/// of the sector without the line `j`, one degree lower.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProductQuotient {
    /// Dimension of the span of the products.
    pub products: usize,
    /// Positions (in order of increasing size) of fields that span the
    /// quotient.
    pub representatives: Vec<usize>,
}

/// Positions of the products and derivatives of the monomials of one degree.
struct Tables {
    coordinates: usize,
    degree: usize,
    /// Degrees `D - 1`, `D` and `D + 1`.
    lower: Monomials,
    middle: Monomials,
    upper: Monomials,
    /// `[t * coordinates + k]`: position of `x_k m_t` in `upper`.
    raised: Vec<u32>,
    /// `[p * coordinates + k]`: position of `x_k m_p` (degree `D - 1`) in
    /// `middle`.
    raised_lower: Vec<u32>,
    /// `[t * coordinates + u]`: position of `m_t / x_u` in `lower`, or
    /// `u32::MAX`.
    divided: Vec<u32>,
}

impl Tables {
    fn new(coordinates: usize, degree: usize) -> Result<Self, SolverError> {
        if degree == 0 {
            return Err(SolverError::InvalidInput(
                "tangent fields need at least degree 1".into(),
            ));
        }
        let lower = Monomials::new(coordinates, degree - 1)?;
        let middle = Monomials::new(coordinates, degree)?;
        let upper = Monomials::new(coordinates, degree + 1)?;
        let raise = |from: &Monomials, to: &Monomials| -> Result<Vec<u32>, SolverError> {
            let mut out = Vec::with_capacity(from.len() * coordinates);
            for exponents in from.list() {
                for variable in 0..coordinates {
                    let mut product = *exponents;
                    product[variable] += 1;
                    out.push(to.position(&product).ok_or_else(missing)? as u32);
                }
            }
            Ok(out)
        };
        let raised = raise(&middle, &upper)?;
        let raised_lower = raise(&lower, &middle)?;
        let mut divided = Vec::with_capacity(middle.len() * coordinates);
        for exponents in middle.list() {
            for variable in 0..coordinates {
                divided.push(if exponents[variable] == 0 {
                    u32::MAX
                } else {
                    let mut quotient = *exponents;
                    quotient[variable] -= 1;
                    lower.position(&quotient).ok_or_else(missing)? as u32
                });
            }
        }
        Ok(Self {
            coordinates,
            degree,
            lower,
            middle,
            upper,
            raised,
            raised_lower,
            divided,
        })
    }
}

fn missing() -> SolverError {
    SolverError::InvalidInput("monomial tables are inconsistent".into())
}

fn input(message: String) -> SolverError {
    SolverError::InvalidInput(message)
}

/// Solutions of a sparse homogeneous linear system.
struct Kernel {
    vectors: Vec<Vec<(u32, Fe)>>,
}

impl TangentFields {
    /// About the bytes of the terms of these fields in memory (actions and
    /// components), for the budget of the fields that prefetch jobs hand to their
    /// sectors.
    pub(crate) fn heap_bytes(&self) -> usize {
        let terms: usize = self
            .actions
            .iter()
            .map(|action| {
                action.dimension.len()
                    + action.divergence.len()
                    + action.derivatives.iter().map(Vec::len).sum::<usize>()
            })
            .sum::<usize>()
            + self.components.iter().map(Vec::len).sum::<usize>();
        terms * std::mem::size_of::<(u32, Fe)>()
    }

    /// The fields of `degree` tangent to every line of `lines`, at a point.
    ///
    /// The dimension does not enter, but the masses and invariants of the
    /// family do (through the derivatives). Every basis vector of the kernel
    /// is applied to every line of the sector and refused when it is not
    /// tangent.
    pub fn generate(
        family: &IntegralFamily,
        point: &SweepPoint,
        lines: &[usize],
        options: &TangentOptions,
    ) -> Result<Self, SolverError> {
        let geometry = Geometry::new(family, point)?;
        let arith = point.arith();
        check_lines(lines, geometry.denominators())?;
        if options.workers == 0 {
            return Err(input("the number of workers must be positive".into()));
        }
        let tables = Tables::new(geometry.coordinates(), options.degree)?;
        with_threads(options.workers, || {
            Self::build(&geometry, &tables, arith, point.prime(), lines, None)
        })
    }

    /// As [`Self::generate`], in the thread pool of the caller. (Building a
    /// pool inside a worker of another one would make that worker run the jobs
    /// of its own pool while it waits, nested on its stack.)
    pub(super) fn generate_here(
        family: &IntegralFamily,
        point: &SweepPoint,
        lines: &[usize],
        degree: usize,
    ) -> Result<Self, SolverError> {
        let geometry = Geometry::new(family, point)?;
        check_lines(lines, geometry.denominators())?;
        let tables = Tables::new(geometry.coordinates(), degree)?;
        Self::build(
            &geometry,
            &tables,
            point.arith(),
            point.prime(),
            lines,
            None,
        )
    }

    /// The fields of one degree more than those of `lower`, as a set that gives
    /// the same relations in the sector: the products of the fields of `lower`
    /// with the numerators of the sector and the homogenising coordinate, and
    /// the fields that no product with any coordinate gives. (A product with a
    /// line gives a relation of the sector without that line.) The products are
    /// as sparse as the fields of `lower`; a basis of all fields is not.
    pub(super) fn generate_above(
        family: &IntegralFamily,
        point: &SweepPoint,
        lower: &Self,
    ) -> Result<Self, SolverError> {
        let geometry = Geometry::new(family, point)?;
        let tables = Tables::new(geometry.coordinates(), lower.degree + 1)?;
        Self::build(
            &geometry,
            &tables,
            point.arith(),
            point.prime(),
            &lower.lines,
            Some(lower).filter(|lower| !lower.components.is_empty()),
        )
    }

    fn build(
        geometry: &Geometry,
        tables: &Tables,
        arith: &Arith,
        prime: u64,
        lines: &[usize],
        lower: Option<&Self>,
    ) -> Result<Self, SolverError> {
        let components = geometry.components();
        let unknowns = components * tables.middle.len();
        let rows = constraint_rows(geometry, tables, arith, lines);
        let constraints = rows.len();
        let kernel = kernel(arith, unknowns, rows)?;
        let nullity = kernel.vectors.len();
        // Tangency of every kernel vector, by application.
        let failed = kernel
            .vectors
            .par_iter()
            .with_min_len(min_len())
            .filter(|vector| !is_tangent(geometry, tables, arith, lines, vector))
            .count();
        if failed > 0 {
            return Err(SolverError::Certification(format!(
                "{failed} of {nullity} fields are not tangent to the sector's lines"
            )));
        }
        // Independent actions: greedy on evaluations, the products of lower
        // fields first, then the smallest fields.
        let evaluations = Evaluation::new(geometry, tables, arith, nullity);
        let mut basis = Echelon::new(arith, evaluations.width(geometry));
        let mut kept: Vec<Vec<(u32, Fe)>> = Vec::new();
        if let Some(lower) = lower {
            let below = Tables::new(geometry.coordinates(), lower.degree)?;
            let numerators =
                (0..geometry.coordinates()).filter(|coordinate| !lines.contains(coordinate));
            for coordinate in numerators.chain(lines.iter().copied()) {
                for vector in &lower.components {
                    let product = product(&below, components, vector, coordinate);
                    if !is_tangent(geometry, tables, arith, lines, &product) {
                        return Err(SolverError::Certification(
                            "a product of a field is not tangent to the sector's lines".into(),
                        ));
                    }
                    let new = basis.insert(evaluations.signature(arith, &product));
                    if new && !lines.contains(&coordinate) {
                        kept.push(product);
                    }
                }
            }
        }
        let signatures = kernel
            .vectors
            .par_iter()
            .with_min_len(min_len())
            .map(|vector| evaluations.signature(arith, vector))
            .collect::<Vec<_>>();
        let mut order: Vec<usize> = (0..nullity).collect();
        order.sort_by_key(|&q| (kernel.vectors[q].len(), q));
        for &q in &order {
            if basis.insert(signatures[q].clone()) {
                kept.push(kernel.vectors[q].clone());
            }
        }
        if basis.rank() == basis.width() {
            return Err(SolverError::Certification(
                "the number of evaluation points caps the action rank".into(),
            ));
        }
        let actions = kept
            .par_iter()
            .with_min_len(min_len())
            .map(|vector| action(geometry, tables, arith, vector))
            .collect::<Vec<_>>();
        Ok(Self {
            lines: lines.to_vec(),
            degree: tables.degree,
            denominators: geometry.denominators(),
            unknowns,
            constraints,
            nullity,
            prime,
            actions,
            components: kept,
        })
    }

    /// The fields as bytes, to be read again at the same prime.
    pub fn to_bytes(&self, point: &SweepPoint) -> Result<Vec<u8>, SolverError> {
        let arith = point.arith();
        let stored = StoredFields {
            version: TANGENT_FIELDS_VERSION,
            prime: self.prime,
            lines: self.lines.iter().map(|&line| line as u32).collect(),
            degree: self.degree as u32,
            denominators: self.denominators as u32,
            unknowns: self.unknowns as u64,
            constraints: self.constraints as u64,
            nullity: self.nullity as u64,
            components: self
                .components
                .iter()
                .map(|vector| {
                    vector
                        .iter()
                        .map(|&(column, value)| (column, arith.to_u64(value)))
                        .collect()
                })
                .collect(),
        };
        bincode::serde::encode_to_vec(&stored, bincode::config::standard())
            .map_err(|error| input(format!("stored fields: {error}")))
    }

    /// The number of fields in a file, without checking them.
    pub(super) fn stored_count(bytes: &[u8]) -> Option<usize> {
        let (stored, _): (StoredFields, usize) =
            bincode::serde::decode_from_slice(bytes, bincode::config::standard()).ok()?;
        (stored.version == TANGENT_FIELDS_VERSION).then_some(stored.components.len())
    }

    /// Read fields that [`Self::to_bytes`] wrote for the same sector, prime and
    /// degree: every field is applied to every line again, so a file of another
    /// family, sector or point is refused.
    pub fn from_bytes(
        bytes: &[u8],
        family: &IntegralFamily,
        point: &SweepPoint,
        lines: &[usize],
        degree: usize,
    ) -> Result<Self, SolverError> {
        Self::decode(bytes, family, point, lines, degree, true)
    }

    /// As [`Self::from_bytes`] for bytes that this process made with
    /// [`Self::to_bytes`] or already read with [`Self::from_bytes`] (the encoded
    /// fields a [`super::SweepCache`] keeps in memory): the fields are not applied to
    /// the lines again; the header (version, prime, degree, lines, denominators) is
    /// checked as there.
    pub(super) fn from_verified_bytes(
        bytes: &[u8],
        family: &IntegralFamily,
        point: &SweepPoint,
        lines: &[usize],
        degree: usize,
    ) -> Result<Self, SolverError> {
        Self::decode(bytes, family, point, lines, degree, false)
    }

    fn decode(
        bytes: &[u8],
        family: &IntegralFamily,
        point: &SweepPoint,
        lines: &[usize],
        degree: usize,
        check: bool,
    ) -> Result<Self, SolverError> {
        let (stored, used): (StoredFields, usize) =
            bincode::serde::decode_from_slice(bytes, bincode::config::standard())
                .map_err(|error| input(format!("stored fields: {error}")))?;
        let geometry = Geometry::new(family, point)?;
        check_lines(lines, geometry.denominators())?;
        if stored.version != TANGENT_FIELDS_VERSION
            || used != bytes.len()
            || stored.prime != point.prime()
            || stored.degree as usize != degree
            || stored.denominators as usize != geometry.denominators()
            || !stored
                .lines
                .iter()
                .map(|&line| line as usize)
                .eq(lines.iter().copied())
        {
            return Err(input(
                "stored fields of another sector, degree or prime".into(),
            ));
        }
        let arith = point.arith();
        let tables = Tables::new(geometry.coordinates(), degree)?;
        let limit = tables.middle.len() * geometry.components();
        let vectors: Vec<Vec<(u32, Fe)>> = stored
            .components
            .iter()
            .map(|vector| {
                vector
                    .iter()
                    .map(|&(column, value)| (column, arith.from_u64(value)))
                    .collect()
            })
            .collect();
        // Columns in range and in order always; tangency only for bytes from outside.
        let bad = vectors
            .par_iter()
            .with_min_len(min_len())
            .any(|vector: &Vec<(u32, Fe)>| {
                vector.iter().any(|&(column, _)| column as usize >= limit)
                    || vector.windows(2).any(|w| w[0].0 >= w[1].0)
                    || (check && !is_tangent(&geometry, &tables, arith, lines, vector))
            });
        if bad {
            return Err(SolverError::Certification(
                "stored fields are not tangent to the lines of the sector".into(),
            ));
        }
        let actions = vectors
            .par_iter()
            .with_min_len(min_len())
            .map(|vector| action(&geometry, &tables, arith, vector))
            .collect();
        Ok(Self {
            lines: lines.to_vec(),
            degree,
            denominators: geometry.denominators(),
            unknowns: stored.unknowns as usize,
            constraints: stored.constraints as usize,
            nullity: stored.nullity as usize,
            prime: stored.prime,
            actions,
            components: vectors,
        })
    }

    pub fn lines(&self) -> &[usize] {
        &self.lines
    }

    pub fn degree(&self) -> usize {
        self.degree
    }

    pub fn denominators(&self) -> usize {
        self.denominators
    }

    /// Unknown coefficients of the linear system.
    pub fn unknowns(&self) -> usize {
        self.unknowns
    }

    /// Constraints of the linear system.
    pub fn constraints(&self) -> usize {
        self.constraints
    }

    /// Dimension of the space of tangent fields.
    pub fn nullity(&self) -> usize {
        self.nullity
    }

    /// Dimension of the tangent fields modulo those that act as zero.
    pub fn action_rank(&self) -> usize {
        self.actions.len()
    }

    pub fn prime(&self) -> u64 {
        self.prime
    }

    /// The first `count` fields only: an incomplete set, for tests.
    #[doc(hidden)]
    pub fn truncated(mut self, count: usize) -> Self {
        self.actions.truncate(count);
        self.components.truncate(count);
        self
    }

    /// Negate the divergence part of one field's relations, leaving its
    /// components as they are: a test of the certificate, which must notice.
    /// Hidden from the documentation.
    #[doc(hidden)]
    pub fn with_negated_divergence(mut self, point: &SweepPoint, field: usize) -> Self {
        let arith = point.arith();
        if let Some(action) = self.actions.get_mut(field) {
            for (_, value) in &mut action.divergence {
                *value = arith.neg(*value);
            }
        }
        self
    }

    /// A number of the content of every kept field, in their order: of the degree
    /// and the places of its nonzero coefficients, which do not depend on the prime
    /// (but for the accident of a coefficient that the prime divides).
    pub fn content_ids(&self) -> Vec<u64> {
        self.components
            .iter()
            .map(|vector| {
                let mut columns: Vec<u32> = vector.iter().map(|&(column, _)| column).collect();
                columns.sort_unstable();
                let mut hasher = blake3::Hasher::new();
                hasher.update(&(self.degree as u32).to_le_bytes());
                for column in columns {
                    hasher.update(&column.to_le_bytes());
                }
                let mut id = [0u8; 8];
                id.copy_from_slice(&hasher.finalize().as_bytes()[..8]);
                u64::from_le_bytes(id)
            })
            .collect()
    }

    /// Component monomials of the kept fields, in their order.
    pub fn component_sizes(&self) -> Vec<usize> {
        self.actions
            .iter()
            .map(|action| action.components)
            .collect()
    }

    /// The quotient of these fields by the products `x_j W`, `W` a field of
    /// `children` (pairs of the pinched line `j` and the fields of the sector
    /// without it, one degree lower).
    pub fn quotient_by_products(
        &self,
        family: &IntegralFamily,
        point: &SweepPoint,
        children: &[(usize, &TangentFields)],
    ) -> Result<ProductQuotient, SolverError> {
        let geometry = Geometry::new(family, point)?;
        let arith = point.arith();
        let mut products: Vec<(usize, Vec<Vec<Fe>>)> = Vec::new();
        let top = Tables::new(geometry.coordinates(), self.degree)?;
        let mut child_tables = None;
        let evaluation = Evaluation::new(&geometry, &top, arith, self.nullity);
        for &(line, child) in children {
            let expected: Vec<usize> = self.lines.iter().copied().filter(|&l| l != line).collect();
            if !self.lines.contains(&line) || child.lines != expected {
                return Err(input(format!(
                    "the fields of child {:?} are not those of the sector without line {line}",
                    child.lines
                )));
            }
            if child.degree + 1 != self.degree
                || child.prime != self.prime
                || self.prime != point.prime()
            {
                return Err(input(
                    "product fields need a child of one degree less at the same prime".into(),
                ));
            }
            if child_tables.is_none() {
                child_tables = Some(Tables::new(geometry.coordinates(), child.degree)?);
            }
            let child_table = child_tables.as_ref().ok_or_else(missing)?;
            let vectors = child
                .actions
                .iter()
                .map(|action| evaluation.product(&geometry, child_table, arith, action, line))
                .collect();
            products.push((line, vectors));
        }
        let mut basis = Echelon::new(arith, evaluation.width(&geometry));
        for (_, vectors) in &products {
            for vector in vectors {
                basis.insert(vector.clone());
            }
        }
        let span = basis.rank();
        let mut representatives = Vec::new();
        for (position, action) in self.actions.iter().enumerate() {
            let vector = evaluation.of_action(&geometry, &top, arith, action);
            if basis.insert(vector) {
                representatives.push(position);
            }
        }
        if basis.rank() == basis.width() {
            return Err(SolverError::Certification(
                "the number of evaluation points caps the product span".into(),
            ));
        }
        Ok(ProductQuotient {
            products: span,
            representatives,
        })
    }
}

fn check_lines(lines: &[usize], denominators: usize) -> Result<(), SolverError> {
    let mut seen = vec![false; denominators];
    if lines.is_empty() {
        return Err(input("a sector needs at least one line".into()));
    }
    for &line in lines {
        if line >= denominators || std::mem::replace(&mut seen[line], true) {
            return Err(input(format!("line {line} is not a distinct denominator")));
        }
    }
    Ok(())
}

/// One constraint per line `j` and monomial without `x_j`: the coefficient of
/// that monomial in `V(x_j)` vanishes.
fn constraint_rows(
    geometry: &Geometry,
    tables: &Tables,
    arith: &Arith,
    lines: &[usize],
) -> Vec<Vec<(u32, Fe)>> {
    let components = geometry.components();
    let mut rows = Vec::new();
    for &line in lines {
        let mut by_monomial = vec![u32::MAX; tables.upper.len()];
        for (t, exponents) in tables.middle.list().iter().enumerate() {
            if exponents[line] > 0 {
                // x_line divides every monomial of this unknown's image.
                continue;
            }
            for component in 0..components {
                for &(coordinate, value) in geometry.derivative(line, component) {
                    if coordinate as usize == line {
                        continue;
                    }
                    let target =
                        tables.raised[t * tables.coordinates + coordinate as usize] as usize;
                    if by_monomial[target] == u32::MAX {
                        by_monomial[target] = rows.len() as u32;
                        rows.push(Vec::new());
                    }
                    let row: &mut Vec<(u32, Fe)> = &mut rows[by_monomial[target] as usize];
                    let column = (t * components + component) as u32;
                    match row.last_mut() {
                        Some((last, entry)) if *last == column => {
                            *entry = arith.add(*entry, value);
                        }
                        _ => row.push((column, value)),
                    }
                }
            }
        }
    }
    // One column can meet one row through two coordinates.
    for row in &mut rows {
        row.sort_by_key(|&(column, _)| column);
        let mut merged: Vec<(u32, Fe)> = Vec::with_capacity(row.len());
        for &(column, value) in row.iter() {
            match merged.last_mut() {
                Some((last, entry)) if *last == column => *entry = arith.add(*entry, value),
                _ => merged.push((column, value)),
            }
        }
        merged.retain(|&(_, value)| !arith.is_zero(value));
        *row = merged;
    }
    rows.retain(|row| !row.is_empty());
    rows
}

/// The kernel of a sparse system, by elimination with the sparse columns
/// last: columns in order of increasing use, rows in order of length.
fn kernel(
    arith: &Arith,
    columns: usize,
    mut rows: Vec<Vec<(u32, Fe)>>,
) -> Result<Kernel, SolverError> {
    let mut use_count = vec![0u32; columns];
    for row in &rows {
        for &(column, _) in row {
            use_count[column as usize] += 1;
        }
    }
    let mut order: Vec<u32> = (0..columns as u32).collect();
    order.sort_by_key(|&column| use_count[column as usize]);
    let mut place = vec![0u32; columns];
    for (position, &column) in order.iter().enumerate() {
        place[column as usize] = position as u32;
    }
    for row in &mut rows {
        for entry in row.iter_mut() {
            entry.0 = place[entry.0 as usize];
        }
        row.sort_by_key(|&(column, _)| column);
    }
    rows.sort_by_key(Vec::len);
    let mut pivots: Vec<Vec<(u32, Fe)>> = vec![Vec::new(); columns];
    let mut work = vec![arith.zero(); columns];
    for row in rows {
        for &(column, value) in &row {
            work[column as usize] = value;
        }
        let mut column = row[0].0 as usize;
        while column < columns {
            let value = work[column];
            if arith.is_zero(value) {
                column += 1;
                continue;
            }
            if pivots[column].is_empty() {
                let inverse = arith.inv(value).ok_or_else(missing)?;
                let mut pivot = Vec::new();
                for (position, entry) in work.iter_mut().enumerate().skip(column) {
                    if !arith.is_zero(*entry) {
                        pivot.push((position as u32, arith.mul(*entry, inverse)));
                        *entry = arith.zero();
                    }
                }
                pivots[column] = pivot;
                break;
            }
            for &(position, entry) in &pivots[column] {
                let target = &mut work[position as usize];
                *target = arith.sub_mul(*target, value, entry);
            }
            column += 1;
        }
    }
    let free: Vec<usize> = (0..columns).filter(|&c| pivots[c].is_empty()).collect();
    let vectors = free
        .par_iter()
        .with_min_len(min_len())
        .map_init(
            || vec![arith.zero(); columns],
            |values, &column| {
                values.fill(arith.zero());
                values[column] = arith.one();
                for position in (0..columns).rev() {
                    let pivot = &pivots[position];
                    if pivot.is_empty() {
                        continue;
                    }
                    let mut sum = arith.zero();
                    for &(other, entry) in &pivot[1..] {
                        let value = values[other as usize];
                        if !arith.is_zero(value) {
                            sum = arith.add_mul(sum, entry, value);
                        }
                    }
                    values[position] = arith.neg(sum);
                }
                let mut vector: Vec<(u32, Fe)> = Vec::new();
                for (position, &value) in values.iter().enumerate() {
                    if !arith.is_zero(value) {
                        vector.push((order[position], value));
                    }
                }
                vector.sort_by_key(|&(column, _)| column);
                vector
            },
        )
        .collect();
    Ok(Kernel { vectors })
}

/// The product of a field and a coordinate.
fn product(
    tables: &Tables,
    components: usize,
    vector: &[(u32, Fe)],
    coordinate: usize,
) -> Vec<(u32, Fe)> {
    let mut product: Vec<(u32, Fe)> = vector
        .iter()
        .map(|&(column, value)| {
            let (t, component) = (column as usize / components, column as usize % components);
            let raised = tables.raised[t * tables.coordinates + coordinate] as usize;
            ((raised * components + component) as u32, value)
        })
        .collect();
    product.sort_by_key(|&(column, _)| column);
    product
}

/// Whether `V(x_j)` is divisible by `x_j` for every line, by application.
fn is_tangent(
    geometry: &Geometry,
    tables: &Tables,
    arith: &Arith,
    lines: &[usize],
    vector: &[(u32, Fe)],
) -> bool {
    let components = geometry.components();
    let mut image = vec![arith.zero(); tables.upper.len()];
    lines.iter().all(|&line| {
        image.fill(arith.zero());
        for &(column, value) in vector {
            let (t, component) = (column as usize / components, column as usize % components);
            for &(coordinate, derivative) in geometry.derivative(line, component) {
                let target = tables.raised[t * tables.coordinates + coordinate as usize] as usize;
                image[target] = arith.add_mul(image[target], value, derivative);
            }
        }
        image
            .iter()
            .zip(tables.upper.list())
            .all(|(value, exponents)| exponents[line] > 0 || arith.is_zero(*value))
    })
}

/// The action of one kernel vector.
fn action(
    geometry: &Geometry,
    tables: &Tables,
    arith: &Arith,
    vector: &[(u32, Fe)],
) -> FieldAction {
    let components = geometry.components();
    let coordinates = tables.coordinates;
    let middle = tables.middle.list();
    let mut dimension = vec![arith.zero(); tables.middle.len()];
    let mut divergence = vec![arith.zero(); tables.middle.len()];
    let mut derivatives = vec![vec![arith.zero(); tables.upper.len()]; geometry.denominators()];
    for &(column, value) in vector {
        let (t, component) = (column as usize / components, column as usize % components);
        if geometry.is_diagonal(component) {
            dimension[t] = arith.add(dimension[t], value);
        }
        for (variable, &exponent) in middle[t].iter().enumerate().take(geometry.denominators()) {
            if exponent == 0 {
                continue;
            }
            let lowered = tables.divided[t * coordinates + variable] as usize;
            let factor = arith.mul(value, arith.from_u64(u64::from(exponent)));
            for &(coordinate, derivative) in geometry.derivative(variable, component) {
                let target =
                    tables.raised_lower[lowered * coordinates + coordinate as usize] as usize;
                divergence[target] = arith.add_mul(divergence[target], factor, derivative);
            }
        }
        for (denominator, image) in derivatives.iter_mut().enumerate() {
            for &(coordinate, derivative) in geometry.derivative(denominator, component) {
                let target = tables.raised[t * coordinates + coordinate as usize] as usize;
                image[target] = arith.add_mul(image[target], value, derivative);
            }
        }
    }
    let sparse = |dense: Vec<Fe>| -> Polynomial {
        dense
            .into_iter()
            .enumerate()
            .filter(|(_, value)| !arith.is_zero(*value))
            .map(|(position, value)| (position as u32, value))
            .collect()
    };
    FieldAction {
        components: vector.len(),
        dimension: sparse(dimension),
        divergence: sparse(divergence),
        derivatives: derivatives.into_iter().map(sparse).collect(),
    }
}

/// Evaluation of actions at random points: two fields act alike exactly when
/// their evaluations at enough points agree (up to a probability ~1/p).
struct Evaluation {
    points: Vec<[Fe; super::monomials::MAX_VARIABLES]>,
    /// `[point][monomial of the degree]`, degrees D - 1, D, D + 1.
    lower: Vec<Vec<Fe>>,
    middle: Vec<Vec<Fe>>,
    upper: Vec<Vec<Fe>>,
    /// `(D, E, V(x_c))` at every point of the unit field of one component
    /// column (`monomial * components + component`).
    images: Vec<Vec<Fe>>,
}

/// The value of a monomial.
fn monomial_value(arith: &Arith, exponents: &Exponents, x: &[Fe]) -> Fe {
    let mut value = arith.one();
    for (variable, &exponent) in exponents.iter().enumerate() {
        for _ in 0..exponent {
            value = arith.mul(value, x[variable]);
        }
    }
    value
}

impl Evaluation {
    /// Enough points that a field space of dimension `fields` is never cut
    /// off by the number of evaluations.
    fn new(geometry: &Geometry, tables: &Tables, arith: &Arith, fields: usize) -> Self {
        let per_point = geometry.denominators() + 2;
        let count = fields.div_ceil(per_point) + 24;
        let mut random = StdRng::seed_from_u64(POINT_SEED);
        let points: Vec<_> = (0..count)
            .map(|_| {
                let mut point = [arith.zero(); super::monomials::MAX_VARIABLES];
                for value in &mut point[..geometry.coordinates()] {
                    *value = arith.from_u64(random.random());
                }
                point
            })
            .collect();
        let table = |monomials: &Monomials| -> Vec<Vec<Fe>> {
            points
                .iter()
                .map(|point| {
                    monomials
                        .list()
                        .iter()
                        .map(|exponents| monomial_value(arith, exponents, point))
                        .collect()
                })
                .collect()
        };
        let (lower, middle, upper) = (
            table(&tables.lower),
            table(&tables.middle),
            table(&tables.upper),
        );
        let components = geometry.components();
        let denominators = geometry.denominators();
        // The derivative forms at every point.
        let forms: Vec<Vec<Fe>> = points
            .iter()
            .map(|point| {
                let mut values = Vec::with_capacity(denominators * components);
                for denominator in 0..denominators {
                    for component in 0..components {
                        let mut sum = arith.zero();
                        for &(coordinate, derivative) in geometry.derivative(denominator, component)
                        {
                            sum = arith.add_mul(sum, derivative, point[coordinate as usize]);
                        }
                        values.push(sum);
                    }
                }
                values
            })
            .collect();
        let width = (denominators + 2) * count;
        let images = (0..tables.middle.len() * components)
            .into_par_iter()
            .with_min_len(min_len())
            .map(|column| {
                let (t, component) = (column / components, column % components);
                let exponents = &tables.middle.list()[t];
                let mut out = vec![arith.zero(); width];
                for (index, form) in forms.iter().enumerate() {
                    let slot = &mut out[index * (denominators + 2)..][..denominators + 2];
                    let monomial = middle[index][t];
                    if geometry.is_diagonal(component) {
                        slot[0] = monomial;
                    }
                    let mut divergence = arith.zero();
                    for (variable, &exponent) in exponents.iter().enumerate().take(denominators) {
                        if exponent == 0 {
                            continue;
                        }
                        let lowered = tables.divided[t * tables.coordinates + variable] as usize;
                        let factor =
                            arith.mul(arith.from_u64(u64::from(exponent)), lower[index][lowered]);
                        divergence = arith.add_mul(
                            divergence,
                            factor,
                            form[variable * components + component],
                        );
                    }
                    slot[1] = divergence;
                    for denominator in 0..denominators {
                        slot[2 + denominator] =
                            arith.mul(monomial, form[denominator * components + component]);
                    }
                }
                out
            })
            .collect();
        Self {
            points,
            lower,
            middle,
            upper,
            images,
        }
    }

    /// Length of a signature: `(D, E, V(x_0), ...)` at every point.
    fn width(&self, geometry: &Geometry) -> usize {
        (geometry.denominators() + 2) * self.points.len()
    }

    /// `(D, E, V(x_c))` of a kernel vector, at every point: a combination of the
    /// images of its columns.
    fn signature(&self, arith: &Arith, vector: &[(u32, Fe)]) -> Vec<Fe> {
        let mut out = vec![arith.zero(); self.images.first().map_or(0, Vec::len)];
        for &(column, value) in vector {
            arith.axpy(&mut out, &self.images[column as usize], value);
        }
        out
    }

    /// `(D, E, V(x_c))` of a stored action, at every point.
    fn of_action(
        &self,
        geometry: &Geometry,
        tables: &Tables,
        arith: &Arith,
        action: &FieldAction,
    ) -> Vec<Fe> {
        let _ = (geometry, tables);
        let per_point = action.derivatives.len() + 2;
        let mut out = vec![arith.zero(); per_point * self.points.len()];
        let value = |polynomial: &Polynomial, table: &[Fe]| {
            polynomial.iter().fold(arith.zero(), |sum, &(position, c)| {
                arith.add_mul(sum, c, table[position as usize])
            })
        };
        for index in 0..self.points.len() {
            let slot = &mut out[index * per_point..(index + 1) * per_point];
            slot[0] = value(&action.dimension, &self.middle[index]);
            slot[1] = value(&action.divergence, &self.middle[index]);
            for (denominator, polynomial) in action.derivatives.iter().enumerate() {
                slot[2 + denominator] = value(polynomial, &self.upper[index]);
            }
        }
        out
    }

    /// The signature of the product `x_line W`, `W` a field of one degree
    /// less.
    fn product(
        &self,
        geometry: &Geometry,
        child: &Tables,
        arith: &Arith,
        action: &FieldAction,
        line: usize,
    ) -> Vec<Fe> {
        let per_point = geometry.denominators() + 2;
        let mut out = vec![arith.zero(); per_point * self.points.len()];
        let _ = child;
        for index in 0..self.points.len() {
            // The child has degree D - 1: its components live on `lower`
            // and its derivatives on `middle`, both tabulated here.
            let value = |polynomial: &Polynomial, table: &[Fe]| {
                polynomial.iter().fold(arith.zero(), |sum, &(position, c)| {
                    arith.add_mul(sum, c, table[position as usize])
                })
            };
            let x = self.points[index][line];
            let dimension = value(&action.dimension, &self.lower[index]);
            let divergence = value(&action.divergence, &self.lower[index]);
            let derivatives: Vec<Fe> = action
                .derivatives
                .iter()
                .map(|polynomial| value(polynomial, &self.middle[index]))
                .collect();
            let slot = &mut out[index * per_point..(index + 1) * per_point];
            slot[0] = arith.mul(dimension, x);
            // div(x W) = x div(W) + W(x).
            slot[1] = arith.add(arith.mul(divergence, x), derivatives[line]);
            for (denominator, &derivative) in derivatives.iter().enumerate() {
                slot[2 + denominator] = arith.mul(derivative, x);
            }
        }
        out
    }
}

/// A row-echelon basis of evaluation vectors.
struct Echelon {
    arith: Arith,
    width: usize,
    rows: Vec<Vec<Fe>>,
    pivots: Vec<usize>,
}

impl Echelon {
    fn new(arith: &Arith, width: usize) -> Self {
        Self {
            arith: arith.clone(),
            width,
            rows: Vec::new(),
            pivots: Vec::new(),
        }
    }

    fn width(&self) -> usize {
        self.width
    }

    fn rank(&self) -> usize {
        self.rows.len()
    }

    /// Whether the vector extends the span (it is then a new basis row).
    fn insert(&mut self, mut vector: Vec<Fe>) -> bool {
        let arith = self.arith.clone();
        for (row, &pivot) in self.rows.iter().zip(&self.pivots) {
            let value = vector[pivot];
            if !arith.is_zero(value) {
                arith.axpy(&mut vector, row, arith.neg(value));
            }
        }
        let Some(pivot) = vector.iter().position(|&value| !arith.is_zero(value)) else {
            return false;
        };
        let Some(inverse) = arith.inv(vector[pivot]) else {
            return false;
        };
        arith.scale(&mut vector, inverse);
        self.rows.push(vector);
        self.pivots.push(pivot);
        true
    }
}
