//! The local solve of one sector.
//!
//! The box of a sector ([`SectorBox`]) is solved level by level. A level is
//! one numerator degree and one dot state; the relations of the seeds of
//! degree `r` have their leading terms at degree `r + D` (`D` the degree of the
//! fields), with the same dot state. Within a level:
//!
//! 1. *peel*: a seed whose relations solve some columns of the level without
//!    the rest, after one elimination of its own, becomes a block;
//! 2. *front*: the remaining columns are eliminated over the seeds, one after
//!    the other; a row with a single column leaves the front. The pivot of a
//!    row is its hardest column, so the free columns depend on the column
//!    order alone, not on the order of the seeds;
//! 3. *scan*: every relation of the level is tested against a random solution
//!    of everything so far. A violated one is a *late relation* between the
//!    free columns.
//!
//! The relations that are used are recorded with their row operations. A
//! demand (a weighted sum of integrals of the box) is reduced by the adjoint of
//! these operations: it becomes a sum of free columns (the local masters of the
//! sector) and, through the pinching terms of the used relations, of integrals
//! with a line of the sector pinched.

mod push;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use rand::{Rng, SeedableRng, rngs::StdRng};
use rayon::prelude::*;

use super::super::SolverError;
use super::boxes::{MAX_DOTTED, MAX_SLOTS, Powers, SectorBox, pack, unpack};
use super::fields::TangentFields;
use super::flat::{Layout, SweepShape};
use super::point::{Arith, Deferred, Fe, SweepPoint};
use super::rows::{RowField, Rows, Templates, Terms};
use push::Children;
pub(super) use push::PushPlan;

use super::structure::{
    BlockRecord, FrontRecord, LateRecord, LevelRecord, ReplayRefusal, SECTOR_STRUCTURE_VERSION,
    SectorStructure,
};

/// Sectors of at most this many lines are peeled by default.
const MAX_PEEL_LINES: usize = 11;

/// Version of the learning algorithm and its order of columns.
pub const SECTOR_SOLVE_VERSION: u32 = 1;

/// An integral with canonical residues as coefficients.
pub type WeightedIntegral = (Vec<i16>, u64);

/// Options of [`LearnedSector::learn`].
#[derive(Clone, Debug)]
pub struct LearnOptions {
    /// Whether to peel seed blocks first; the default peels in sectors of at
    /// most ten lines, where it is faster.
    pub peel: Option<bool>,
    /// Threads of the scan; 0 uses the current thread pool. The result does
    /// not depend on it.
    pub workers: usize,
    /// Random numbers of the solution and of the sampling of late relations.
    pub seed: u64,
}

impl Default for LearnOptions {
    fn default() -> Self {
        Self {
            peel: None,
            workers: 1,
            seed: 7,
        }
    }
}

/// What the learn found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LearnReport {
    /// Integrals of the box.
    pub columns: usize,
    /// Relations of the box (fields times seeds).
    pub relations: usize,
    /// Blocks of the peel.
    pub blocks: usize,
    /// Relations used by the blocks and the fronts.
    pub used_rows: usize,
    /// Largest front.
    pub front: usize,
    /// Free columns: the integrals no relation reaches.
    pub free: Vec<Vec<i16>>,
    /// Late relations.
    pub late: usize,
    /// Parameters (columns of the box that are no pivot in their level).
    pub parameters: usize,
    /// Free columns per (numerator degree, dot state).
    pub free_by_level: BTreeMap<(usize, usize), usize>,
}

/// Wall seconds of the parts of a learn or replay.
#[derive(Clone, Copy, Debug, Default)]
pub struct LearnSeconds {
    /// The seed blocks and their values.
    pub blocks: f64,
    /// The elimination fronts.
    pub fronts: f64,
    /// Late relations, and the checks of a replay.
    pub checks: f64,
}

/// A relation that a reduction subtracted: the relation of the field at
/// position `field` of the fields that were learned with, at the integral
/// `seed`, with this weight.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Multiplier {
    pub field: u32,
    pub seed: Vec<i16>,
    pub weight: u64,
}

/// Result of one demand.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SectorReduction {
    /// Local masters: free columns with their coefficients, hardest first.
    pub masters: Vec<WeightedIntegral>,
    /// Integrals with a line of the sector pinched, and demand integrals of
    /// other sectors, sorted.
    pub pushes: Vec<WeightedIntegral>,
    /// The relations that were subtracted (empty unless they were asked for):
    /// `demand = masters + pushes + sum weight * relation`.
    pub multipliers: Vec<Multiplier>,
    /// Pinched terms summed (before merging).
    pub pinched_terms: usize,
    /// Relations used by the demand.
    pub relations: usize,
}

/// Result of one demand, with the pinched integrals as flat arrays.
pub(super) struct FlatReduction {
    pub(super) masters: Vec<WeightedIntegral>,
    pub(super) children: Children,
    pub(super) pinched_terms: usize,
    pub(super) relations: usize,
    pub(super) multipliers: Vec<Multiplier>,
    /// Wall seconds of the adjoint and of the push.
    pub(super) adjoint_seconds: f64,
    pub(super) push_seconds: f64,
}

/// A seed: a monomial of the numerators and a dot state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seed {
    degree: usize,
    state: usize,
    monomial: usize,
}

/// The seed block of the peel: the relations that solve the columns.
struct Block {
    seed: Seed,
    rows: Vec<u32>,
    solved: Vec<u32>,
    /// `[solved][row]`: the combination of the rows.
    weights: Vec<Fe>,
}

/// One step of the elimination front.
#[derive(Clone, Copy)]
enum Event {
    /// `row k <- weight * (raw row + pending)`.
    Create { row: u32, raw: u32, weight: Fe },
    /// `pending -= weight * row j`, of a row under creation.
    Subtract { other: u32, weight: Fe },
    /// `row k -= weight * row j`.
    Eliminate { row: u32, other: u32, weight: Fe },
    /// `column = -(row k without the column)`.
    Solve { row: u32, column: u32 },
}

#[derive(Default)]
struct Front {
    rows: Vec<(u32, Seed)>,
    events: Vec<Event>,
    /// Number of rows created.
    created: usize,
    /// The columns of the level the front solves.
    columns: Vec<u32>,
}

struct Level {
    degree: usize,
    state: usize,
    blocks: Vec<Block>,
    front: Front,
    /// Free columns of this level.
    free: Vec<u32>,
}

/// A relation between the parameters.
struct Late {
    field: u32,
    seed: Seed,
    /// Coefficients of the raw relation on the parameters, after the
    /// elimination of everything that is solved.
    raw: Vec<Fe>,
    /// The same relation fully reduced against the other late relations: one
    /// on its own pivot, zero on the other pivots.
    weights: Vec<Fe>,
    /// The parameter that the relation fixes.
    pivot: usize,
}

/// A row that enters a front: its field, its entries, and what was subtracted
/// from it (number of an older row, factor).
type FreshRow = (u32, Vec<Fe>, Vec<(usize, Fe)>);

/// A used relation with its weight in a demand.
struct Used {
    field: u32,
    seed: Seed,
    weight: Fe,
}

/// Geometry of the columns.
struct Columns {
    numerators: usize,
    /// `[degree][index]` monomials of the numerators.
    monomials: Vec<Vec<[i8; MAX_SLOTS]>>,
    /// `[variables][degree]`: monomials of a degree below this one.
    counts: Vec<Vec<usize>>,
    /// `[degree][state]`: first column.
    offsets: Vec<Vec<usize>>,
    count: usize,
    /// Powers per column.
    powers: Vec<Powers>,
    /// Hardness of each column (larger is harder).
    hardness: Vec<u32>,
    /// `(numerator degree, dot state)` of each column.
    level: Vec<(u32, u32)>,
}

impl Columns {
    fn new(bx: &SectorBox) -> Result<Self, SolverError> {
        let numerators = bx.numerators().len();
        let rank = bx.rank();
        let binomial = |n: usize, k: usize| -> usize {
            if k > n {
                return 0;
            }
            (0..k).fold(1usize, |value, i| value * (n - i) / (i + 1))
        };
        let number = |degree: usize| -> usize {
            if numerators == 0 {
                usize::from(degree == 0)
            } else {
                binomial(degree + numerators - 1, numerators - 1)
            }
        };
        let mut counts = vec![vec![0; rank + 2]; numerators + 1];
        for (variables, row) in counts.iter_mut().enumerate().skip(1) {
            for (t, entry) in row.iter_mut().enumerate().skip(1) {
                *entry = binomial(t - 1 + variables, variables);
            }
        }
        let mut monomials = Vec::with_capacity(rank + 1);
        let mut offsets = Vec::with_capacity(rank + 1);
        let mut count = 0;
        fn fill(
            list: &mut Vec<[i8; MAX_SLOTS]>,
            current: &mut [i8; MAX_SLOTS],
            position: usize,
            numerators: usize,
            left: usize,
        ) {
            if numerators == 0 {
                if left == 0 {
                    list.push(*current);
                }
                return;
            }
            if position + 1 == numerators {
                current[position] = left as i8;
                list.push(*current);
                current[position] = 0;
                return;
            }
            for exponent in 0..=left {
                current[position] = exponent as i8;
                fill(list, current, position + 1, numerators, left - exponent);
            }
            current[position] = 0;
        }
        for degree in 0..=rank {
            // Colex order by ranks: generated, then sorted by rank.
            let mut list = Vec::with_capacity(number(degree));
            fill(&mut list, &mut [0; MAX_SLOTS], 0, numerators, degree);
            if list.len() != number(degree) {
                return Err(internal("monomial count"));
            }
            offsets.push(
                (0..bx.state_count())
                    .map(|_| {
                        let first = count;
                        count += list.len();
                        first
                    })
                    .collect::<Vec<_>>(),
            );
            monomials.push(list);
        }
        let mut columns = Self {
            numerators,
            monomials,
            counts,
            offsets,
            count,
            powers: Vec::with_capacity(count),
            hardness: vec![0; count],
            level: Vec::with_capacity(count),
        };
        // The ranks must be the positions (the generation order).
        for degree in 0..=rank {
            let mut order: Vec<usize> = (0..columns.monomials[degree].len()).collect();
            order.sort_by_key(|&position| {
                columns.rank(&columns.monomials[degree][position], degree)
            });
            let sorted = order
                .iter()
                .map(|&position| columns.monomials[degree][position])
                .collect::<Vec<_>>();
            columns.monomials[degree] = sorted;
            for (position, monomial) in columns.monomials[degree].iter().enumerate() {
                if columns.rank(monomial, degree) != position {
                    return Err(internal("monomial ranks"));
                }
            }
        }
        for degree in 0..=rank {
            for state in 0..bx.state_count() {
                for monomial in &columns.monomials[degree] {
                    columns.powers.push(bx_powers(bx, state, monomial));
                    columns.level.push((degree as u32, state as u32));
                }
            }
        }
        let mut order: Vec<u32> = (0..columns.count as u32).collect();
        order.sort_by_key(|&column| {
            let (degree, state) = columns.level[column as usize];
            (degree, state, pack(&columns.powers[column as usize]))
        });
        for (rank, &column) in order.iter().enumerate() {
            columns.hardness[column as usize] = rank as u32;
        }
        Ok(columns)
    }

    /// Rank of a monomial within the numerator monomials of one degree.
    fn rank(&self, exponents: &[i8; MAX_SLOTS], degree: usize) -> usize {
        if self.numerators == 0 {
            return 0;
        }
        let mut left = degree as i64;
        let mut rank = 0;
        for (variable, &exponent) in exponents.iter().enumerate().take(self.numerators - 1) {
            left -= i64::from(exponent);
            rank += self.counts[self.numerators - 1 - variable][left as usize];
        }
        rank
    }

    fn column(&self, degree: usize, state: usize, exponents: &[i8; MAX_SLOTS]) -> usize {
        self.offsets[degree][state] + self.rank(exponents, degree)
    }
}

/// The powers of the integral with the numerator exponents `monomial` (in the
/// box's numerator order) in a dot state.
fn bx_powers(bx: &SectorBox, state: usize, monomial: &[i8; MAX_SLOTS]) -> Powers {
    let mut powers = [0; MAX_SLOTS];
    for (position, &slot) in bx.numerators().iter().enumerate() {
        powers[slot] = -monomial[position];
    }
    for &line in bx.lines() {
        powers[line] = 1;
    }
    for (position, &line) in bx.dotted().iter().enumerate() {
        powers[line] = bx.state(state)[position] as i8;
    }
    powers
}

fn internal(what: &str) -> SolverError {
    SolverError::Certification(format!("internal: {what}"))
}

/// The shifts of the templates, prepared for [`LearnedSector::shift_columns`]:
/// the position of a monomial is a sum over the numerators (but the last) of a
/// table entry that depends on the degree of the numerators after it.
struct ShiftPlan {
    shifts: Vec<ShiftEntry>,
    /// Numerators but the last.
    width: usize,
    /// `[shift * width + numerator]`: where to look up for a degree zero after
    /// the numerator.
    offsets: Vec<i32>,
    table: Vec<u32>,
}

struct ShiftEntry {
    degree: i32,
    /// Of the top degree.
    top: bool,
    /// The numerator that the shift lowers, or -1.
    lowered: i32,
}

impl ShiftPlan {
    fn new(rows: &Rows, columns: &Columns) -> Self {
        let count = columns.numerators;
        let width = count.saturating_sub(1);
        let stride = columns.counts.first().map_or(0, Vec::len);
        let mut offsets = Vec::with_capacity(rows.shifts.len() * width);
        let mut shifts = Vec::with_capacity(rows.shifts.len());
        for shift in rows.shifts.iter() {
            let numerators = &shift.numerators[..count];
            for position in 0..width {
                let after: i32 = numerators[position + 1..]
                    .iter()
                    .map(|&e| i32::from(e))
                    .sum();
                offsets.push(((count - 1 - position) * stride) as i32 + after);
            }
            shifts.push(ShiftEntry {
                degree: shift.degree,
                top: shift.degree == rows.degree as i32,
                lowered: numerators
                    .iter()
                    .position(|&e| e < 0)
                    .map_or(-1, |position| position as i32),
            });
        }
        Self {
            shifts,
            width,
            offsets,
            table: columns
                .counts
                .iter()
                .flat_map(|row| row.iter().map(|&value| value as u32))
                .collect(),
        }
    }
}

/// The learned solution of one sector: which relations, in which order, solve
/// which columns, and which columns stay free.
pub struct LearnedSector {
    bx: SectorBox,
    arith: Arith,
    rows: Rows,
    columns: Columns,
    /// Small integers as field elements.
    small: Vec<Fe>,
    solved: Vec<bool>,
    levels: Vec<Level>,
    late: Vec<Late>,
    /// The parameters: columns of the box that are free in their level.
    parameters: Vec<u32>,
    parameter_of: Vec<i32>,
    /// Random values: a solution of the box's relations.
    solution: Vec<Fe>,
    /// The matrix of the late relations, inverted.
    inverse: Vec<Vec<Fe>>,
    report: LearnReport,
    /// Dot-state index after subtracting a dot pattern: `[state][pattern]`.
    targets: Vec<Vec<i32>>,
    shift_pattern: Vec<u32>,
    shift_plan: ShiftPlan,
    options: LearnOptions,
    seconds: LearnSeconds,
    /// Component counts of the fields.
    field_sizes: Vec<u32>,
}

/// A row over the columns in a level: `rowdot` terms of one part.
fn dot(arith: &Arith, terms: &[(u32, Fe)], values: &[Fe]) -> Fe {
    let mut sum = Deferred::default();
    for &(shift, value) in terms {
        arith.defer(&mut sum, value, values[shift as usize]);
    }
    arith.settle(sum)
}

impl LearnedSector {
    /// Learn the sector: solve its box with the relations of `fields`.
    ///
    /// `cut` lists lines whose pinching terms are dropped (the maximal cut is
    /// the list of all lines). Without a cut every term that pinches a line is
    /// kept.
    pub fn learn(
        fields: &TangentFields,
        point: &SweepPoint,
        bx: &SectorBox,
        cut: &[usize],
        options: &LearnOptions,
    ) -> Result<Self, SolverError> {
        let templates = Templates::new(point.arith(), fields, bx, cut, None)?;
        Self::learn_with(&templates, fields, point, bx, options)
    }

    /// As [`Self::learn`], with the templates of the box.
    pub(super) fn learn_with(
        templates: &Templates,
        fields: &TangentFields,
        point: &SweepPoint,
        bx: &SectorBox,
        options: &LearnOptions,
    ) -> Result<Self, SolverError> {
        let mut learner = Self::prepare(templates, fields, point, bx, options)?;
        learner.in_pool(|learner| learner.run(None))?;
        Ok(learner)
    }

    /// Rebuild the solution from a learned structure at `point` (any value of
    /// the dimension, any prime): no search, every pivot is the recorded one.
    ///
    /// A recorded free column is never a pivot; the free columns of every
    /// level and the final ones, the number of parameters and of late
    /// relations must equal the learn's; `relations` random relations of the
    /// box and all late relations are tested. Any difference is an error.
    pub fn replay(
        structure: &SectorStructure,
        fields: &TangentFields,
        point: &SweepPoint,
        bx: &SectorBox,
        cut: &[usize],
        options: &LearnOptions,
        relations: usize,
    ) -> Result<Self, SolverError> {
        let templates = Templates::new(point.arith(), fields, bx, cut, None)?;
        Self::replay_with(structure, &templates, fields, point, bx, options, relations)
    }

    /// As [`Self::replay`], with the templates of the box.
    pub(super) fn replay_with(
        structure: &SectorStructure,
        templates: &Templates,
        fields: &TangentFields,
        point: &SweepPoint,
        bx: &SectorBox,
        options: &LearnOptions,
        relations: usize,
    ) -> Result<Self, SolverError> {
        if structure.version != SECTOR_STRUCTURE_VERSION {
            return Err(
                ReplayRefusal::Mismatch.error(format!("structure version {}", structure.version))
            );
        }
        let mut learner = Self::prepare(templates, fields, point, bx, options)?;
        learner.check_structure(structure, fields)?;
        learner.in_pool(|learner| learner.run(Some((structure, relations))))?;
        Ok(learner)
    }

    /// The state before the first level.
    fn prepare(
        templates: &Templates,
        fields: &TangentFields,
        point: &SweepPoint,
        bx: &SectorBox,
        options: &LearnOptions,
    ) -> Result<Self, SolverError> {
        let input = |message: &str| SolverError::InvalidInput(message.into());
        if fields.prime() != point.prime() {
            return Err(input("the fields and the point have different primes"));
        }
        let arith = point.arith().clone();
        if fields.actions.is_empty() {
            return Err(input("the sector has no tangent field"));
        }
        let rows = templates.at(&arith, point.dimension());
        let columns = Columns::new(bx)?;
        let degree = rows.degree;
        if bx.rank() < degree {
            return Err(input("the box is smaller than the degree of the fields"));
        }
        let mut patterns: Vec<[u8; MAX_DOTTED]> = Vec::new();
        let mut shift_pattern = Vec::with_capacity(rows.shifts.len());
        for shift in rows.shifts.iter() {
            let position = patterns
                .iter()
                .position(|p| *p == shift.dots)
                .unwrap_or_else(|| {
                    patterns.push(shift.dots);
                    patterns.len() - 1
                });
            shift_pattern.push(position as u32);
        }
        let targets: Vec<Vec<i32>> = (0..bx.state_count())
            .map(|state| {
                patterns
                    .iter()
                    .map(|dots| {
                        let mut powers = *bx.state(state);
                        for (power, &dot) in powers.iter_mut().zip(dots) {
                            if *power <= dot {
                                return -1;
                            }
                            *power -= dot;
                        }
                        bx.state_index(&powers).map_or(-1, |index| index as i32)
                    })
                    .collect()
            })
            .collect();
        let count = columns.count;
        Ok(Self {
            bx: bx.clone(),
            small: (0..=96).map(|value| arith.from_u64(value)).collect(),
            solved: vec![false; count],
            levels: Vec::new(),
            late: Vec::new(),
            parameters: Vec::new(),
            parameter_of: vec![-1; count],
            solution: vec![arith.zero(); count],
            inverse: Vec::new(),
            report: LearnReport {
                columns: count,
                ..LearnReport::default()
            },
            targets,
            shift_pattern,
            shift_plan: ShiftPlan::new(&rows, &columns),
            arith,
            rows,
            columns,
            options: options.clone(),
            seconds: LearnSeconds::default(),
            field_sizes: fields_sizes(fields),
        })
    }

    /// Run in the thread pool of the options.
    fn in_pool(
        &mut self,
        work: impl FnOnce(&mut Self) -> Result<(), SolverError> + Send,
    ) -> Result<(), SolverError> {
        if self.options.workers == 0 {
            return work(self);
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(self.options.workers)
            .build()
            .map_err(|error| SolverError::InvalidInput(format!("thread pool: {error}")))?;
        pool.install(|| work(self))
    }

    /// The structure of a learned sector, to replay it at other points.
    pub fn structure(&self) -> SectorStructure {
        let mut levels: Vec<LevelRecord> = self
            .levels
            .iter()
            .map(|level| {
                let mut free = level.free.clone();
                free.sort_unstable();
                LevelRecord {
                    degree: level.degree as u32,
                    state: level.state as u32,
                    blocks: level
                        .blocks
                        .iter()
                        .map(|block| BlockRecord {
                            seed: block.seed.monomial as u32,
                            fields: block.rows.clone(),
                            solved: block.solved.clone(),
                        })
                        .collect(),
                    front: level
                        .front
                        .rows
                        .iter()
                        .map(|&(field, seed)| FrontRecord {
                            field,
                            seed: seed.monomial as u32,
                        })
                        .collect(),
                    free,
                    late: Vec::new(),
                }
            })
            .collect();
        for late in &self.late {
            let position = self.levels.iter().position(|level| {
                level.degree == late.seed.degree && level.state == late.seed.state
            });
            if let Some(position) = position {
                levels[position].late.push(LateRecord {
                    field: late.field,
                    seed: late.seed.monomial as u32,
                    pivot: self.parameters[late.pivot],
                });
            }
        }
        let mut free: Vec<u32> = self.final_free();
        free.sort_unstable();
        SectorStructure {
            version: SECTOR_STRUCTURE_VERSION,
            slots: self.bx.slots() as u32,
            lines: self.bx.lines().iter().map(|&l| l as u32).collect(),
            dotted: self
                .bx
                .dotted()
                .iter()
                .zip(self.bx.maxima())
                .map(|(&line, &power)| (line as u32, power as u32))
                .collect(),
            states: (0..self.bx.state_count())
                .map(|s| *self.bx.state(s))
                .collect(),
            rank: self.bx.rank() as u32,
            field_degree: self.rows.degree as u32,
            field_sizes: self.field_sizes.clone(),
            levels,
            free,
            parameters: self.parameters.len() as u32,
            late: self.late.len() as u32,
        }
    }

    /// Whether the structure is of this box and these fields.
    fn check_structure(
        &self,
        structure: &SectorStructure,
        fields: &TangentFields,
    ) -> Result<(), SolverError> {
        let same = structure.slots as usize == self.bx.slots()
            && structure
                .lines
                .iter()
                .map(|&l| l as usize)
                .eq(self.bx.lines().iter().copied())
            && structure
                .dotted
                .iter()
                .map(|&(line, power)| (line as usize, power as usize))
                .eq(self
                    .bx
                    .dotted()
                    .iter()
                    .copied()
                    .zip(self.bx.maxima().iter().copied()))
            && structure.states
                == (0..self.bx.state_count())
                    .map(|s| *self.bx.state(s))
                    .collect::<Vec<_>>()
            && structure.rank as usize == self.bx.rank()
            && structure.field_degree as usize == self.rows.degree
            && structure.field_sizes == fields_sizes(fields)
            && structure.levels.len()
                == (self.bx.rank() - self.rows.degree + 1) * self.bx.state_count();
        if same {
            Ok(())
        } else {
            Err(ReplayRefusal::Mismatch
                .error("the structure is of another box, other fields or another degree"))
        }
    }

    pub fn report(&self) -> &LearnReport {
        &self.report
    }

    /// Where the time of the learn or replay went.
    pub fn seconds(&self) -> LearnSeconds {
        self.seconds
    }

    pub fn sector(&self) -> &SectorBox {
        &self.bx
    }

    /// The free columns (local masters), hardest first.
    pub fn free_columns(&self) -> &[Vec<i16>] {
        &self.report.free
    }

    // ---------------------------------------------------------------- seeds

    /// The monomial of a seed's numerators.
    fn monomial(&self, seed: Seed) -> &[i8; MAX_SLOTS] {
        &self.columns.monomials[seed.degree][seed.monomial]
    }

    /// Columns of all shifts of a seed (`-1`: outside the box or pinched).
    /// Only the shifts of the leading degree with `leading`.
    fn shift_columns(&self, seed: Seed, leading: bool, out: &mut Vec<i32>) {
        let monomial = self.monomial(seed);
        let count = self.columns.numerators;
        // Degrees of the seed's last numerators.
        let mut suffixes = [0i32; MAX_SLOTS + 1];
        for position in (0..count).rev() {
            suffixes[position] = suffixes[position + 1] + i32::from(monomial[position]);
        }
        out.clear();
        out.resize(self.rows.shifts.len(), -1);
        let plan = &self.shift_plan;
        let targets = &self.targets[seed.state];
        for (index, (entry, shift)) in out.iter_mut().zip(&plan.shifts).enumerate() {
            if leading && !shift.top {
                continue;
            }
            let degree = seed.degree as i32 + shift.degree;
            if degree < 0 || degree > self.bx.rank() as i32 {
                continue;
            }
            let target = targets[self.shift_pattern[index] as usize];
            if target < 0 || (shift.lowered >= 0 && monomial[shift.lowered as usize] == 0) {
                continue;
            }
            let mut column = self.columns.offsets[degree as usize][target as usize];
            let first = index * plan.width;
            for (offset, suffix) in plan.offsets[first..first + plan.width]
                .iter()
                .zip(&suffixes[1..])
            {
                column += plan.table[(offset + suffix) as usize] as usize;
            }
            *entry = column as i32;
        }
    }

    /// Values of the shifts at `values` (zero outside the box).
    fn shift_values(&self, columns: &[i32], values: &[Fe]) -> Vec<Fe> {
        columns
            .iter()
            .map(|&column| {
                if column >= 0 {
                    values[column as usize]
                } else {
                    self.arith.zero()
                }
            })
            .collect()
    }

    /// Value of the relation of `field` at `seed`, the shifts having the
    /// values `values`.
    fn relation_value(&self, field: u32, seed: Seed, values: &[Fe]) -> Fe {
        let arith = &self.arith;
        let row: &RowField = &self.rows.fields[field as usize];
        let monomial = self.monomial(seed);
        let mut total = dot(arith, &row.constant, values);
        for (position, terms) in row.fixed.powers.iter().enumerate() {
            let sum = dot(arith, terms, values);
            let power = self.bx.state(seed.state)[position] as usize;
            total = arith.add_mul(total, sum, self.small[power]);
        }
        for (position, terms) in row.fixed.numerators.iter().enumerate() {
            let exponent = monomial[position];
            if exponent != 0 {
                let sum = dot(arith, terms, values);
                total = arith.add_mul(total, sum, self.small[exponent as usize]);
            }
        }
        total
    }

    /// Visit the `(shift, coefficient)` terms of the relation at a seed.
    fn visit_terms(&self, field: u32, seed: Seed, visit: impl FnMut(u32, Fe)) {
        let row = &self.rows.fields[field as usize];
        let fixed = &row.fixed;
        self.visit_parts(seed, &row.constant, &fixed.powers, &fixed.numerators, visit);
    }

    /// The leading relation terms of a seed (top degree, dots kept).
    fn visit_leading(&self, field: u32, seed: Seed, visit: impl FnMut(u32, Fe)) {
        let row = &self.rows.fields[field as usize];
        let fixed = &row.fixed;
        self.visit_parts(
            seed,
            &row.leading_constant,
            &fixed.leading_powers,
            &fixed.leading_numerators,
            visit,
        );
    }

    /// The terms without a factor, those times a power of a dotted line and
    /// those times a numerator's exponent, at a seed.
    fn visit_parts(
        &self,
        seed: Seed,
        constant: &Terms,
        powers: &[Terms],
        numerators: &[Terms],
        mut visit: impl FnMut(u32, Fe),
    ) {
        let monomial = self.monomial(seed);
        let arith = &self.arith;
        for &(shift, value) in constant {
            visit(shift, value);
        }
        for (position, terms) in powers.iter().enumerate() {
            let power = self.small[self.bx.state(seed.state)[position] as usize];
            for &(shift, value) in terms {
                visit(shift, arith.mul(value, power));
            }
        }
        for (position, terms) in numerators.iter().enumerate() {
            let exponent = monomial[position];
            if exponent != 0 {
                let power = self.small[exponent as usize];
                for &(shift, value) in terms {
                    visit(shift, arith.mul(value, power));
                }
            }
        }
    }

    /// `weights[column] -= weight * coefficient` for a relation at a seed.
    fn subtract_relation(
        &self,
        field: u32,
        seed: Seed,
        weight: Fe,
        columns: &[i32],
        weights: &mut [Deferred],
    ) {
        let arith = &self.arith;
        let row = &self.rows.fields[field as usize];
        let mut part = |terms: &[(u32, Fe)], factor: Fe| {
            for &(shift, value) in terms {
                let column = columns[shift as usize];
                if column >= 0 {
                    arith.defer(&mut weights[column as usize], factor, value);
                }
            }
        };
        let weight = arith.neg(weight);
        part(&row.constant, weight);
        for (terms, &power) in row.fixed.powers.iter().zip(self.bx.state(seed.state)) {
            part(terms, arith.mul(weight, self.small[power as usize]));
        }
        for (terms, &exponent) in row.fixed.numerators.iter().zip(self.monomial(seed)) {
            if exponent != 0 {
                part(terms, arith.mul(weight, self.small[exponent as usize]));
            }
        }
    }

    // ---------------------------------------------------------------- learn

    fn run(&mut self, replay: Option<(&SectorStructure, usize)>) -> Result<(), SolverError> {
        let degree = self.rows.degree;
        let mut random = StdRng::seed_from_u64(self.options.seed);
        // Columns below the degree of the relations have no seed of their own.
        for low in 0..degree.min(self.bx.rank() + 1) {
            for state in 0..self.bx.state_count() {
                let first = self.columns.offsets[low][state];
                for position in 0..self.columns.monomials[low].len() {
                    self.add_parameter((first + position) as u32, &mut random);
                }
            }
        }
        let top = self.bx.rank() - degree;
        let mut position = 0;
        for r in 0..=top {
            for state in 0..self.bx.state_count() {
                let record = replay.map(|(structure, _)| &structure.levels[position]);
                position += 1;
                self.solve_level(r, state, &mut random, record)?;
            }
        }
        let started = Instant::now();
        self.finish()?;
        if let Some((structure, relations)) = replay {
            self.check_replay(structure, relations, &mut random)?;
        }
        self.seconds.checks += started.elapsed().as_secs_f64();
        Ok(())
    }

    /// The free columns that stay after the late relations.
    fn final_free(&self) -> Vec<u32> {
        let pivots: BTreeSet<usize> = self.late.iter().map(|late| late.pivot).collect();
        let mut free: Vec<u32> = self
            .parameters
            .iter()
            .enumerate()
            .filter(|(position, _)| !pivots.contains(position))
            .map(|(_, &column)| column)
            .collect();
        free.sort_by_key(|&column| std::cmp::Reverse(self.columns.hardness[column as usize]));
        free
    }

    /// A replay must end where the learn ended, and a random sample of the
    /// relations of the box must hold on a random solution.
    fn check_replay(
        &mut self,
        structure: &SectorStructure,
        relations: usize,
        random: &mut StdRng,
    ) -> Result<(), SolverError> {
        let mut free = self.final_free();
        free.sort_unstable();
        if self.parameters.len() != structure.parameters as usize
            || self.late.len() != structure.late as usize
            || free != structure.free
        {
            return Err(ReplayRefusal::Free.error(format!(
                "{} parameters, {} late relations, {} free columns; the learn had {}, {} and {}",
                self.parameters.len(),
                self.late.len(),
                free.len(),
                structure.parameters,
                structure.late,
                structure.free.len()
            )));
        }
        self.refresh_solution()?;
        let mut violated = 0usize;
        let mut columns = Vec::new();
        for late in &self.late {
            self.shift_columns(late.seed, false, &mut columns);
            let values = self.shift_values(&columns, &self.solution);
            if !self
                .arith
                .is_zero(self.relation_value(late.field, late.seed, &values))
            {
                violated += 1;
            }
        }
        let fields = self.rows.fields.len() as u32;
        let mut last: Option<Seed> = None;
        let mut values: Vec<Fe> = Vec::new();
        for _ in 0..relations.div_ceil(40) {
            let level = &self.levels[random.random_range(0..self.levels.len())];
            let seeds = self.columns.monomials[level.degree].len();
            let seed = Seed {
                degree: level.degree,
                state: level.state,
                monomial: random.random_range(0..seeds),
            };
            if last != Some(seed) {
                self.shift_columns(seed, false, &mut columns);
                values = self.shift_values(&columns, &self.solution);
                last = Some(seed);
            }
            for _ in 0..40 {
                let field = random.random_range(0..fields);
                if !self
                    .arith
                    .is_zero(self.relation_value(field, seed, &values))
                {
                    violated += 1;
                }
            }
        }
        if violated > 0 {
            return Err(ReplayRefusal::Relation.error(format!(
                "{violated} tested relations of the box do not hold"
            )));
        }
        Ok(())
    }

    fn add_parameter(&mut self, column: u32, random: &mut StdRng) {
        self.parameter_of[column as usize] = self.parameters.len() as i32;
        self.parameters.push(column);
        let value = self.arith.from_u64(random.random());
        self.solution[column as usize] = value;
        for late in &mut self.late {
            late.weights
                .resize(self.parameters.len(), self.arith.zero());
            late.raw.resize(self.parameters.len(), self.arith.zero());
        }
    }

    fn solve_level(
        &mut self,
        r: usize,
        state: usize,
        random: &mut StdRng,
        record: Option<&LevelRecord>,
    ) -> Result<(), SolverError> {
        if let Some(record) = record
            && (record.degree as usize != r || record.state as usize != state)
        {
            return Err(ReplayRefusal::Mismatch.error("the levels are in another order"));
        }
        let started = Instant::now();
        let g = r + self.rows.degree;
        let first = self.columns.offsets[g][state];
        let size = self.columns.monomials[g].len();
        let seeds = self.columns.monomials[r].len();
        let mut level = Level {
            degree: r,
            state,
            blocks: Vec::new(),
            front: Front::default(),
            free: Vec::new(),
        };
        // Columns of the level reachable from each seed.
        let mut reach: Vec<Vec<usize>> = Vec::with_capacity(seeds);
        let mut users: Vec<Vec<usize>> = vec![Vec::new(); size];
        let mut columns = Vec::new();
        let leading: Vec<usize> = (0..self.rows.shifts.len())
            .filter(|&h| {
                let shift = &self.rows.shifts[h];
                shift.degree == self.rows.degree as i32 && shift.keeps_dots
            })
            .collect();
        for monomial in 0..seeds {
            let seed = Seed {
                degree: r,
                state,
                monomial,
            };
            self.shift_columns(seed, true, &mut columns);
            let mut own: Vec<usize> = leading
                .iter()
                .filter(|&&h| columns[h] >= 0)
                .map(|&h| columns[h] as usize - first)
                .collect();
            own.sort_unstable();
            own.dedup();
            for &column in &own {
                users[column].push(monomial);
            }
            reach.push(own);
        }
        let usable: Vec<u32> = self
            .rows
            .by_lead
            .iter()
            .copied()
            .filter(|&field| self.rows.fields[field as usize].lead > 0)
            .collect();
        let peel = self
            .options
            .peel
            .unwrap_or_else(|| self.bx.lines().len() <= MAX_PEEL_LINES);
        let mut solved = 0usize;
        match record {
            None if peel => {
                solved = self.peel(&mut level, first, size, &reach, &users, &leading, &usable)?;
            }
            None => {}
            Some(record) => {
                for block in &record.blocks {
                    let monomial = block.seed as usize;
                    if monomial >= seeds
                        || block
                            .fields
                            .iter()
                            .any(|&f| f as usize >= self.rows.fields.len())
                    {
                        return Err(ReplayRefusal::Mismatch.error("a block of another box"));
                    }
                    let seed = Seed {
                        degree: r,
                        state,
                        monomial,
                    };
                    let found = self
                        .block(seed, first, &reach[monomial], &leading, &block.fields)?
                        .ok_or_else(|| ReplayRefusal::Row.error("a block solves nothing"))?;
                    let (mut a, mut b) = (found.solved.clone(), block.solved.clone());
                    a.sort_unstable();
                    b.sort_unstable();
                    if a != b {
                        return Err(ReplayRefusal::Row.error(format!(
                            "a block solves {} columns, the learn {}",
                            a.len(),
                            b.len()
                        )));
                    }
                    for &column in &found.solved {
                        solved += 1;
                        if std::mem::replace(&mut self.solved[column as usize], true) {
                            return Err(ReplayRefusal::Row.error("a column is solved twice"));
                        }
                    }
                    level.blocks.push(found);
                }
            }
        }
        // Values of the peeled columns, in order (they use the parameters and the
        // solved columns of lower levels). A replay needs no values while it
        // runs: it computes the whole solution at its end, for its checks.
        if record.is_none() {
            self.evaluate_blocks(&level)?;
        }
        self.seconds.blocks += started.elapsed().as_secs_f64();
        let started = Instant::now();
        if solved < size {
            self.front(
                &mut level, first, size, &reach, &users, &usable, random, record,
            )?;
        } else if record.is_some_and(|record| !record.front.is_empty()) {
            return Err(ReplayRefusal::Row.error("the learn solved columns of a full level"));
        }
        if let Some(record) = record {
            let mut free = level.free.clone();
            free.sort_unstable();
            if free != record.free {
                return Err(ReplayRefusal::Free.error(format!(
                    "{} free columns in a level, the learn {}",
                    free.len(),
                    record.free.len()
                )));
            }
        }
        self.levels.push(level);
        self.seconds.fronts += started.elapsed().as_secs_f64();
        let started = Instant::now();
        match record {
            None => self.scan(random)?,
            Some(record) => self.apply_late(&record.late, r, state)?,
        }
        self.seconds.checks += started.elapsed().as_secs_f64();
        Ok(())
    }

    /// Append the recorded late relations of a level.
    fn apply_late(
        &mut self,
        records: &[LateRecord],
        degree: usize,
        state: usize,
    ) -> Result<(), SolverError> {
        for record in records {
            let seed = Seed {
                degree,
                state,
                monomial: record.seed as usize,
            };
            if record.field as usize >= self.rows.fields.len()
                || seed.monomial >= self.columns.monomials[degree].len()
                || record.pivot as usize >= self.columns.count
            {
                return Err(ReplayRefusal::Mismatch.error("a relation of another box"));
            }
            let pivot = self.parameter_of[record.pivot as usize];
            if pivot < 0 {
                return Err(
                    ReplayRefusal::Late.error("the pivot of a late relation is no parameter")
                );
            }
            let weights = self.late_row(record.field, seed)?;
            if !self.add_late(record.field, seed, weights, Some(pivot as usize))? {
                return Err(ReplayRefusal::Late
                    .error("a late relation does not fix its recorded parameter"));
            }
        }
        Ok(())
    }

    /// Reduce a relation against the late ones and add it. With `pivot` the
    /// relation must have that parameter; otherwise it is its hardest
    /// parameter. Whether the relation is independent.
    fn add_late(
        &mut self,
        field: u32,
        seed: Seed,
        weights: Vec<Fe>,
        pivot: Option<usize>,
    ) -> Result<bool, SolverError> {
        let mut reduced = weights.clone();
        for late in &self.late {
            let value = reduced[late.pivot];
            if !self.arith.is_zero(value) {
                let factor = self.arith.neg(value);
                self.arith.axpy(&mut reduced, &late.weights, factor);
            }
        }
        let pivot = match pivot {
            Some(pivot) if self.arith.is_zero(reduced[pivot]) => return Ok(false),
            Some(pivot) => pivot,
            None => {
                let hardest = (0..reduced.len())
                    .filter(|&p| !self.arith.is_zero(reduced[p]))
                    .max_by_key(|&p| self.columns.hardness[self.parameters[p] as usize]);
                match hardest {
                    Some(pivot) => pivot,
                    None => return Ok(false),
                }
            }
        };
        let inverse = self
            .arith
            .inv(reduced[pivot])
            .ok_or_else(|| internal("pivot of a late relation"))?;
        self.arith.scale(&mut reduced, inverse);
        for late in &mut self.late {
            let value = late.weights[pivot];
            if !self.arith.is_zero(value) {
                let factor = self.arith.neg(value);
                self.arith.axpy(&mut late.weights, &reduced, factor);
            }
        }
        self.late.push(Late {
            field,
            seed,
            raw: weights,
            weights: reduced,
            pivot,
        });
        Ok(true)
    }

    /// Peel blocks: seeds that solve columns of the level alone.
    #[allow(clippy::too_many_arguments)]
    fn peel(
        &mut self,
        level: &mut Level,
        first: usize,
        size: usize,
        reach: &[Vec<usize>],
        users: &[Vec<usize>],
        leading: &[usize],
        usable: &[u32],
    ) -> Result<usize, SolverError> {
        let seeds = reach.len();
        let mut unsolved: Vec<usize> = reach.iter().map(Vec::len).collect();
        let mut queue: BTreeSet<(usize, usize)> = unsolved
            .iter()
            .enumerate()
            .map(|(seed, &count)| (count, seed))
            .collect();
        let mut deferred: BTreeSet<(usize, usize)> = BTreeSet::new();
        let mut last_failure = vec![0usize; seeds];
        // The seed order of the first dot state of this degree.
        let mut guide: Vec<usize> = Vec::new();
        if level.state > 0 {
            let previous = self.levels.len() - level.state;
            guide = self.levels[previous]
                .blocks
                .iter()
                .map(|block| block.seed.monomial)
                .collect();
        }
        let mut guided = 0;
        let mut solved = 0;
        let mut forced = false;
        let mut progress = true;
        loop {
            if solved >= size {
                break;
            }
            if guided >= guide.len() && queue.is_empty() {
                if deferred.is_empty() || (forced && !progress) {
                    break;
                }
                forced = true;
                progress = false;
                std::mem::swap(&mut queue, &mut deferred);
                for &(_, seed) in &queue {
                    last_failure[seed] = 0;
                }
            }
            let monomial = if guided < guide.len() {
                let seed = guide[guided];
                guided += 1;
                if unsolved[seed] == 0 {
                    continue;
                }
                queue.remove(&(unsolved[seed], seed));
                deferred.remove(&(unsolved[seed], seed));
                seed
            } else {
                let &(count, seed) = queue.iter().next().ok_or_else(|| internal("peel queue"))?;
                queue.remove(&(count, seed));
                if count == 0 {
                    continue;
                }
                seed
            };
            let seed = Seed {
                degree: level.degree,
                state: level.state,
                monomial,
            };
            let tried = unsolved[monomial];
            match self.block(seed, first, &reach[monomial], leading, usable)? {
                None => {
                    last_failure[monomial] = tried;
                    deferred.insert((tried, monomial));
                }
                Some(block) => {
                    progress = true;
                    last_failure[monomial] = tried;
                    for &column in &block.solved {
                        solved += 1;
                        self.solved[column as usize] = true;
                        for &other in &users[column as usize - first] {
                            let old = unsolved[other];
                            unsolved[other] -= 1;
                            queue.remove(&(old, other));
                            deferred.remove(&(old, other));
                            if unsolved[other] > 0 {
                                let ready = last_failure[other] == 0
                                    || unsolved[other] * 100 <= last_failure[other] * 85;
                                if ready {
                                    queue.insert((unsolved[other], other));
                                } else {
                                    deferred.insert((unsolved[other], other));
                                }
                            }
                        }
                    }
                    level.blocks.push(block);
                }
            }
        }
        Ok(solved)
    }

    /// The block of one seed: an elimination on the unsolved columns of its
    /// stencil; `None` when no column is solved.
    fn block(
        &self,
        seed: Seed,
        first: usize,
        reach: &[usize],
        leading: &[usize],
        usable: &[u32],
    ) -> Result<Option<Block>, SolverError> {
        let arith = &self.arith;
        let open: Vec<usize> = reach
            .iter()
            .copied()
            .filter(|&column| !self.solved[first + column])
            .collect();
        let width = open.len();
        if width == 0 {
            return Ok(None);
        }
        let mut columns = Vec::new();
        self.shift_columns(seed, true, &mut columns);
        // Position of each leading shift among the open columns.
        let mut place = vec![usize::MAX; self.rows.shifts.len()];
        for &shift in leading {
            if columns[shift] >= 0 {
                let local = columns[shift] as usize - first;
                if let Ok(position) = open.binary_search(&local) {
                    place[shift] = position;
                }
            }
        }
        // Positions from hardest to easiest.
        let mut hard: Vec<usize> = (0..width).collect();
        hard.sort_by_key(|&position| {
            std::cmp::Reverse(self.columns.hardness[first + open[position]])
        });
        // Rows over the open columns, each followed by its combination of the
        // used relations (at most as many as there are columns or fields).
        let start = width.div_ceil(8) * 8;
        let length = start + width.min(usable.len()).div_ceil(8) * 8;
        let mut rows: Vec<Vec<Fe>> = Vec::new();
        let mut pivots: Vec<usize> = Vec::new();
        let mut used: Vec<u32> = Vec::new();
        let mut row = vec![arith.zero(); length];
        for &field in usable {
            if rows.len() == width {
                break;
            }
            row.fill(arith.zero());
            self.visit_leading(field, seed, |shift, value| {
                let position = place[shift as usize];
                if position != usize::MAX {
                    row[position] = arith.add(row[position], value);
                }
            });
            row[start + rows.len()] = arith.one();
            for (index, pivot) in pivots.iter().enumerate() {
                let value = row[*pivot];
                if !arith.is_zero(value) {
                    arith.axpy(&mut row, &rows[index], arith.neg(value));
                }
            }
            let Some(pivot) = hard
                .iter()
                .copied()
                .find(|&position| !arith.is_zero(row[position]))
            else {
                continue;
            };
            let inverse = arith
                .inv(row[pivot])
                .ok_or_else(|| internal("pivot of a peel block"))?;
            arith.scale(&mut row, inverse);
            for other in rows.iter_mut() {
                let value = other[pivot];
                if !arith.is_zero(value) {
                    arith.axpy(other, &row, arith.neg(value));
                }
            }
            rows.push(row.clone());
            pivots.push(pivot);
            used.push(field);
        }
        let units: Vec<usize> = (0..rows.len())
            .filter(|&index| {
                rows[index][..width]
                    .iter()
                    .filter(|v| !arith.is_zero(**v))
                    .count()
                    == 1
            })
            .collect();
        if units.is_empty() {
            return Ok(None);
        }
        let count = used.len();
        let mut needed = vec![false; count];
        for &index in &units {
            for (needed, weight) in needed.iter_mut().zip(&rows[index][start..]) {
                *needed |= !arith.is_zero(*weight);
            }
        }
        let kept: Vec<usize> = (0..count).filter(|&slot| needed[slot]).collect();
        let mut weights = Vec::with_capacity(units.len() * kept.len());
        for &index in &units {
            weights.extend(kept.iter().map(|&slot| rows[index][start + slot]));
        }
        Ok(Some(Block {
            seed,
            rows: kept.iter().map(|&slot| used[slot]).collect(),
            solved: units
                .iter()
                .map(|&index| (first + open[pivots[index]]) as u32)
                .collect(),
            weights,
        }))
    }

    /// Values of the columns that the blocks of a level solve.
    fn evaluate_blocks(&mut self, level: &Level) -> Result<(), SolverError> {
        let mut columns = Vec::new();
        for block in &level.blocks {
            self.evaluate_block(block, &mut columns);
        }
        Ok(())
    }

    fn evaluate_block(&mut self, block: &Block, columns: &mut Vec<i32>) {
        let arith = self.arith.clone();
        for &column in &block.solved {
            self.solution[column as usize] = arith.zero();
        }
        self.shift_columns(block.seed, false, columns);
        let values = self.shift_values(columns, &self.solution);
        let relation: Vec<Fe> = block
            .rows
            .iter()
            .map(|&field| self.relation_value(field, block.seed, &values))
            .collect();
        for (index, &column) in block.solved.iter().enumerate() {
            let mut sum = Deferred::default();
            let first = index * block.rows.len();
            for (&weight, &value) in block.weights[first..].iter().zip(&relation) {
                arith.defer(&mut sum, weight, value);
            }
            self.solution[column as usize] = arith.neg(arith.settle(sum));
        }
    }

    /// The elimination front on the columns that no block solves.
    #[allow(clippy::too_many_arguments)]
    fn front(
        &mut self,
        level: &mut Level,
        first: usize,
        size: usize,
        reach: &[Vec<usize>],
        users: &[Vec<usize>],
        usable: &[u32],
        random: &mut StdRng,
        record: Option<&LevelRecord>,
    ) -> Result<(), SolverError> {
        let arith = self.arith.clone();
        let seeds = reach.len();
        // A replay never pivots on a free column of the learn.
        let mut is_free = vec![false; size];
        if let Some(record) = record {
            for &column in &record.free {
                if let Some(entry) = (column as usize)
                    .checked_sub(first)
                    .and_then(|position| is_free.get_mut(position))
                {
                    *entry = true;
                }
            }
        }
        let mut groups: Option<std::vec::IntoIter<(usize, Vec<u32>)>> = match record {
            None => None,
            Some(record) => {
                let mut list: Vec<(usize, Vec<u32>)> = Vec::new();
                for row in &record.front {
                    let monomial = row.seed as usize;
                    if monomial >= seeds || row.field as usize >= self.rows.fields.len() {
                        return Err(ReplayRefusal::Mismatch.error("a front row of another box"));
                    }
                    match list.last_mut() {
                        Some((last, fields)) if *last == monomial => fields.push(row.field),
                        _ => list.push((monomial, vec![row.field])),
                    }
                }
                Some(list.into_iter())
            }
        };
        let mut front = Front {
            columns: (0..size)
                .map(|position| (first + position) as u32)
                .filter(|&column| !self.solved[column as usize])
                .collect(),
            ..Front::default()
        };
        // Seeds with the fewest open columns first.
        let mut counts: Vec<usize> = reach
            .iter()
            .map(|own| {
                own.iter()
                    .filter(|&&column| !self.solved[first + column])
                    .count()
            })
            .collect();
        let mut queue: BTreeSet<(usize, usize)> = counts
            .iter()
            .enumerate()
            .filter(|(_, count)| **count > 0)
            .map(|(seed, &count)| (count, seed))
            .collect();
        let mut used = vec![false; seeds];
        // Slots of the active columns: `slot_column[slot]` is a column of the
        // level, `usize::MAX` for a free slot.
        let mut slot_column: Vec<usize> = Vec::new();
        let mut free_slots: Vec<usize> = Vec::new();
        let mut slot_of = vec![usize::MAX; size];
        let mut rows: Vec<Vec<Fe>> = Vec::new();
        let mut values: Vec<Fe> = Vec::new();
        let mut pivots: Vec<usize> = Vec::new();
        let mut created: Vec<u32> = Vec::new();
        let mut columns = Vec::new();
        let mut value_of = vec![arith.zero(); self.rows.shifts.len()];
        let mut open = front.columns.len();
        let mut peak = 0usize;
        loop {
            let (monomial, list): (usize, Vec<u32>) = match &mut groups {
                Some(groups) => match groups.next() {
                    Some(group) => group,
                    None => break,
                },
                None => {
                    let Some(&(count, monomial)) = queue.iter().next() else {
                        break;
                    };
                    if open == 0 {
                        break;
                    }
                    queue.remove(&(count, monomial));
                    used[monomial] = true;
                    (monomial, usable.to_vec())
                }
            };
            let seed = Seed {
                degree: level.degree,
                state: level.state,
                monomial,
            };
            // All leading columns of the seed become active.
            for &column in &reach[monomial] {
                if self.solved[first + column] || slot_of[column] != usize::MAX {
                    continue;
                }
                let slot = match free_slots.pop() {
                    Some(slot) => {
                        slot_column[slot] = column;
                        slot
                    }
                    None => {
                        slot_column.push(column);
                        slot_column.len() - 1
                    }
                };
                slot_of[column] = slot;
                if record.is_some() {
                    continue;
                }
                for &other in &users[column] {
                    if !used[other] {
                        queue.remove(&(counts[other], other));
                        counts[other] -= 1;
                        queue.insert((counts[other], other));
                    }
                }
            }
            let width = slot_column.len();
            let padded = width.div_ceil(8) * 8;
            for other in &mut rows {
                if other.len() < padded {
                    other.resize(padded, arith.zero());
                }
            }
            self.shift_columns(seed, false, &mut columns);
            for (shift, entry) in value_of.iter_mut().enumerate() {
                *entry = if columns[shift] >= 0 {
                    self.solution[columns[shift] as usize]
                } else {
                    arith.zero()
                };
            }
            let mut zeros = 0;
            let mut added = 0;
            // The rows of some fields at a time: every older row is read once
            // per chunk when the chunk is reduced, and once when it is
            // eliminated from it. (The reduced rows do not depend on the chunks.)
            'fields: for chunk in list.chunks(if record.is_some() { 24 } else { 8 }) {
                let old = rows.len();
                let mut fresh: Vec<FreshRow> = Vec::new();
                for &field in chunk {
                    let mut row = vec![arith.zero(); padded];
                    let mut any = false;
                    self.visit_leading(field, seed, |shift, value| {
                        let column = columns[shift as usize];
                        if column < 0 {
                            return;
                        }
                        let slot = slot_of[column as usize - first];
                        if slot != usize::MAX {
                            row[slot] = arith.add(row[slot], value);
                            any = true;
                        }
                    });
                    if any {
                        fresh.push((field, row, Vec::new()));
                    } else if record.is_some() {
                        return Err(
                            ReplayRefusal::Row.error("a front row does not touch the level")
                        );
                    }
                }
                for (index, (other, &pivot)) in rows.iter().zip(&pivots).enumerate() {
                    for (_, row, subtracted) in &mut fresh {
                        let value = row[pivot];
                        if !arith.is_zero(value) {
                            subtracted.push((index, value));
                            arith.axpy(row, other, arith.neg(value));
                        }
                    }
                }
                for (field, mut row, mut subtracted) in fresh {
                    for index in old..rows.len() {
                        let value = row[pivots[index]];
                        if !arith.is_zero(value) {
                            subtracted.push((index, value));
                            arith.axpy(&mut row, &rows[index], arith.neg(value));
                        }
                    }
                    let pivot = (0..width)
                        .filter(|&slot| !arith.is_zero(row[slot]) && !is_free[slot_column[slot]])
                        .max_by_key(|&slot| self.columns.hardness[first + slot_column[slot]]);
                    let Some(pivot) = pivot else {
                        if record.is_some() {
                            return Err(ReplayRefusal::Row.error("a front row is dependent"));
                        }
                        zeros += 1;
                        if zeros > 40 && added > 0 {
                            self.eliminate_chunk(
                                old,
                                &mut rows,
                                &mut values,
                                &pivots,
                                &created,
                                &mut front,
                            );
                            break 'fields;
                        }
                        continue;
                    };
                    zeros = 0;
                    let raw = front.rows.len() as u32;
                    front.rows.push((field, seed));
                    let row_id = front.created as u32;
                    front.created += 1;
                    let mut value = match record {
                        None => self.relation_value(field, seed, &value_of),
                        Some(_) => arith.zero(),
                    };
                    for &(index, weight) in &subtracted {
                        front.events.push(Event::Subtract {
                            other: created[index],
                            weight,
                        });
                        value = arith.sub_mul(value, weight, values[index]);
                    }
                    let inverse = arith
                        .inv(row[pivot])
                        .ok_or_else(|| internal("pivot of the front"))?;
                    front.events.push(Event::Create {
                        row: row_id,
                        raw,
                        weight: inverse,
                    });
                    arith.scale(&mut row, inverse);
                    value = arith.mul(value, inverse);
                    for index in old..rows.len() {
                        let entry = rows[index][pivot];
                        if arith.is_zero(entry) {
                            continue;
                        }
                        arith.axpy(&mut rows[index], &row, arith.neg(entry));
                        values[index] = arith.sub_mul(values[index], entry, value);
                        front.events.push(Event::Eliminate {
                            row: created[index],
                            other: row_id,
                            weight: entry,
                        });
                    }
                    rows.push(row);
                    values.push(value);
                    pivots.push(pivot);
                    created.push(row_id);
                    added += 1;
                }
                self.eliminate_chunk(old, &mut rows, &mut values, &pivots, &created, &mut front);
            }
            peak = peak.max(width - free_slots.len());
            // Rows that are left with one column leave the front.
            let mut index = 0;
            while index < rows.len() {
                let nonzero = rows[index]
                    .iter()
                    .filter(|v| !arith.is_zero(**v))
                    .take(2)
                    .count();
                if nonzero != 1 {
                    index += 1;
                    continue;
                }
                let slot = pivots[index];
                let column = (first + slot_column[slot]) as u32;
                self.solution[column as usize] = arith.neg(values[index]);
                self.solved[column as usize] = true;
                open -= 1;
                slot_of[slot_column[slot]] = usize::MAX;
                slot_column[slot] = usize::MAX;
                free_slots.push(slot);
                front.events.push(Event::Solve {
                    row: created[index],
                    column,
                });
                rows.swap_remove(index);
                values.swap_remove(index);
                pivots.swap_remove(index);
                created.swap_remove(index);
            }
        }
        // Columns that stay unsolved and are no pivot are parameters.
        let mut is_pivot = vec![false; size];
        for &pivot in &pivots {
            is_pivot[slot_column[pivot]] = true;
        }
        let mut free: Vec<u32> = front
            .columns
            .iter()
            .copied()
            .filter(|&column| !self.solved[column as usize] && !is_pivot[column as usize - first])
            .collect();
        free.sort_by_key(|&column| std::cmp::Reverse(self.columns.hardness[column as usize]));
        for &column in &free {
            self.add_parameter(column, random);
        }
        level.free = free;
        for index in 0..rows.len() {
            let slot = pivots[index];
            let column = first + slot_column[slot];
            let mut value = values[index];
            for (other, entry) in rows[index].iter().enumerate() {
                if other != slot && !arith.is_zero(*entry) {
                    let other_column = first + slot_column[other];
                    value = arith.add_mul(value, *entry, self.solution[other_column]);
                }
            }
            self.solution[column] = arith.neg(value);
            self.solved[column] = true;
            front.events.push(Event::Solve {
                row: created[index],
                column: column as u32,
            });
        }
        self.report.front = self.report.front.max(peak);
        level.front = front;
        Ok(())
    }

    /// Eliminate the pivots of the rows from number `old` on, which are reduced
    /// against each other, from the rows before.
    fn eliminate_chunk(
        &self,
        old: usize,
        rows: &mut [Vec<Fe>],
        values: &mut [Fe],
        pivots: &[usize],
        created: &[u32],
        front: &mut Front,
    ) {
        let arith = &self.arith;
        let (before, after) = rows.split_at_mut(old);
        let (own, new) = values.split_at_mut(old);
        for (index, (row, value)) in before.iter_mut().zip(own).enumerate() {
            for (position, other) in after.iter().enumerate() {
                let entry = row[pivots[old + position]];
                if arith.is_zero(entry) {
                    continue;
                }
                arith.axpy(row, other, arith.neg(entry));
                *value = arith.sub_mul(*value, entry, new[position]);
                front.events.push(Event::Eliminate {
                    row: created[index],
                    other: created[old + position],
                    weight: entry,
                });
            }
        }
    }

    /// Test all relations of the last level against the random solution and
    /// extract the late relations.
    fn scan(&mut self, random: &mut StdRng) -> Result<(), SolverError> {
        let (degree, state) = {
            let level = self.levels.last().ok_or_else(|| internal("no level"))?;
            (level.degree, level.state)
        };
        let seeds = self.columns.monomials[degree].len();
        let mut flagged: Option<Vec<(u32, usize)>> = None;
        loop {
            let current = flagged.take();
            let violated = {
                let this = &*self;
                let test = |monomial: usize,
                            field: u32,
                            columns: &mut Vec<i32>,
                            values: &mut Vec<Fe>,
                            key: &mut usize|
                 -> bool {
                    let seed = Seed {
                        degree,
                        state,
                        monomial,
                    };
                    if *key != monomial {
                        this.shift_columns(seed, false, columns);
                        *values = this.shift_values(columns, &this.solution);
                        *key = monomial;
                    }
                    !this.arith.is_zero(this.relation_value(field, seed, values))
                };
                match &current {
                    None => (0..seeds)
                        .into_par_iter()
                        .flat_map_iter(|monomial| {
                            let (mut columns, mut values, mut key) =
                                (Vec::new(), Vec::new(), usize::MAX);
                            let mut found = Vec::new();
                            for field in 0..this.rows.fields.len() as u32 {
                                if test(monomial, field, &mut columns, &mut values, &mut key) {
                                    found.push((field, monomial));
                                }
                            }
                            found
                        })
                        .collect::<Vec<_>>(),
                    Some(list) => list
                        .par_chunks(64)
                        .flat_map_iter(|chunk| {
                            let (mut columns, mut values, mut key) =
                                (Vec::new(), Vec::new(), usize::MAX);
                            let mut found = Vec::new();
                            for &(field, monomial) in chunk {
                                if test(monomial, field, &mut columns, &mut values, &mut key) {
                                    found.push((field, monomial));
                                }
                            }
                            found
                        })
                        .collect::<Vec<_>>(),
                }
            };
            if violated.is_empty() {
                return Ok(());
            }
            let mut violated = violated;
            violated.sort_by_key(|&(field, monomial)| (monomial, field));
            // Sample relations until two in a row give nothing new.
            let mut made = 0;
            let mut dependent = 0;
            for _ in 0..64 {
                if dependent >= 2 {
                    break;
                }
                let &(field, monomial) = &violated[random.random_range(0..violated.len())];
                let seed = Seed {
                    degree,
                    state,
                    monomial,
                };
                let weights = self.late_row(field, seed)?;
                if !self.add_late(field, seed, weights, None)? {
                    dependent += 1;
                    continue;
                }
                dependent = 0;
                made += 1;
            }
            if made == 0 {
                return Err(SolverError::Certification(
                    "relations are violated but none of the sampled ones is independent".into(),
                ));
            }
            self.refresh_solution()?;
            flagged = Some(violated);
        }
    }

    /// The coefficients of a relation on the parameters: the relation minus
    /// everything that the elimination solves.
    fn late_row(&mut self, field: u32, seed: Seed) -> Result<Vec<Fe>, SolverError> {
        let mut weights = vec![Deferred::default(); self.columns.count];
        let mut columns = Vec::new();
        self.shift_columns(seed, false, &mut columns);
        // The weights carry minus the relation; only the span matters.
        let one = self.arith.neg(self.arith.one());
        self.subtract_relation(field, seed, one, &columns, &mut weights);
        self.adjoint(&mut weights, &mut None)?;
        Ok(self
            .parameters
            .iter()
            .map(|&column| self.arith.settle(weights[column as usize]))
            .collect())
    }

    /// Random values of the parameters that satisfy the late relations, and
    /// the solution of everything that is solved.
    fn refresh_solution(&mut self) -> Result<(), SolverError> {
        let arith = self.arith.clone();
        let mut values: Vec<Fe> = self
            .parameters
            .iter()
            .map(|&column| self.solution[column as usize])
            .collect();
        // The relations are fully reduced against each other: fix the pivots.
        for late in &self.late {
            let mut sum = arith.zero();
            for (position, weight) in late.weights.iter().enumerate() {
                if position != late.pivot && !arith.is_zero(*weight) {
                    sum = arith.add_mul(sum, *weight, values[position]);
                }
            }
            values[late.pivot] = arith.neg(sum);
        }
        for (position, &column) in self.parameters.iter().enumerate() {
            self.solution[column as usize] = values[position];
        }
        self.forward()
    }

    /// Recompute the solution of every solved column from the parameters.
    fn forward(&mut self) -> Result<(), SolverError> {
        let levels = std::mem::take(&mut self.levels);
        let mut columns = Vec::new();
        for level in &levels {
            for block in &level.blocks {
                self.evaluate_block(block, &mut columns);
            }
            self.forward_front(&level.front)?;
        }
        self.levels = levels;
        Ok(())
    }

    fn forward_front(&mut self, front: &Front) -> Result<(), SolverError> {
        let arith = self.arith.clone();
        for &column in &front.columns {
            if self.parameter_of[column as usize] < 0 {
                self.solution[column as usize] = arith.zero();
            }
        }
        let mut values = vec![arith.zero(); front.created];
        let mut pending = arith.zero();
        let mut columns = Vec::new();
        let mut last: Option<Seed> = None;
        let mut shifts: Vec<Fe> = Vec::new();
        for &event in &front.events {
            match event {
                Event::Subtract { other, weight } => {
                    pending = arith.sub_mul(pending, weight, values[other as usize]);
                }
                Event::Create { row, raw, weight } => {
                    let (field, seed) = front.rows[raw as usize];
                    if last != Some(seed) {
                        self.shift_columns(seed, false, &mut columns);
                        shifts = self.shift_values(&columns, &self.solution);
                        last = Some(seed);
                    }
                    let value = arith.add(self.relation_value(field, seed, &shifts), pending);
                    values[row as usize] = arith.mul(value, weight);
                    pending = arith.zero();
                }
                Event::Eliminate { row, other, weight } => {
                    let value = arith.mul(weight, values[other as usize]);
                    values[row as usize] = arith.sub(values[row as usize], value);
                }
                Event::Solve { row, column } => {
                    self.solution[column as usize] = arith.neg(values[row as usize]);
                    // The columns of the level's seeds may change below.
                    last = None;
                }
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------- adjoint

    /// Apply the transposed elimination to `weights`, level by level from the
    /// top; `used` collects the relations.
    fn adjoint(
        &self,
        weights: &mut [Deferred],
        used: &mut Option<&mut Vec<Used>>,
    ) -> Result<(), SolverError> {
        let arith = &self.arith;
        let mut columns = Vec::new();
        let mut combination: Vec<Deferred> = Vec::new();
        for level in self.levels.iter().rev() {
            self.adjoint_front(&level.front, weights, used)?;
            for block in level.blocks.iter().rev() {
                combination.clear();
                combination.resize(block.rows.len(), Deferred::default());
                let mut nonzero = false;
                for (index, &column) in block.solved.iter().enumerate() {
                    let weight = arith.settle(weights[column as usize]);
                    if arith.is_zero(weight) {
                        continue;
                    }
                    nonzero = true;
                    let first = index * block.rows.len();
                    for (entry, &own) in combination.iter_mut().zip(&block.weights[first..]) {
                        arith.defer(entry, weight, own);
                    }
                }
                if !nonzero {
                    continue;
                }
                self.shift_columns(block.seed, false, &mut columns);
                for (slot, &weight) in combination.iter().enumerate() {
                    let weight = arith.settle(weight);
                    if arith.is_zero(weight) {
                        continue;
                    }
                    self.subtract_relation(block.rows[slot], block.seed, weight, &columns, weights);
                    if let Some(list) = used.as_deref_mut() {
                        list.push(Used {
                            field: block.rows[slot],
                            seed: block.seed,
                            weight,
                        });
                    }
                }
                for &column in &block.solved {
                    if !arith.is_zero(arith.settle(weights[column as usize])) {
                        return Err(SolverError::Certification(
                            "a block leaves a weight on a column it solves".into(),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn adjoint_front(
        &self,
        front: &Front,
        weights: &mut [Deferred],
        used: &mut Option<&mut Vec<Used>>,
    ) -> Result<(), SolverError> {
        let arith = &self.arith;
        if front.created == 0 {
            return Ok(());
        }
        let any = front
            .columns
            .iter()
            .any(|&column| !arith.is_zero(arith.settle(weights[column as usize])));
        if !any {
            return Ok(());
        }
        let mut row_weight = vec![arith.zero(); front.created];
        let mut lambda = arith.zero();
        let mut columns = Vec::new();
        let mut last: Option<Seed> = None;
        for event in front.events.iter().rev() {
            match *event {
                Event::Solve { row, column } => {
                    let weight = arith.settle(weights[column as usize]);
                    row_weight[row as usize] = arith.add(row_weight[row as usize], weight);
                }
                Event::Eliminate { row, other, weight } => {
                    let value = row_weight[row as usize];
                    if !arith.is_zero(value) {
                        row_weight[other as usize] =
                            arith.sub_mul(row_weight[other as usize], weight, value);
                    }
                }
                Event::Create { row, raw, weight } => {
                    let value = row_weight[row as usize];
                    row_weight[row as usize] = arith.zero();
                    lambda = if arith.is_zero(value) {
                        arith.zero()
                    } else {
                        arith.mul(value, weight)
                    };
                    if !arith.is_zero(lambda) {
                        let (field, seed) = front.rows[raw as usize];
                        if last != Some(seed) {
                            self.shift_columns(seed, false, &mut columns);
                            last = Some(seed);
                        }
                        self.subtract_relation(field, seed, lambda, &columns, weights);
                        if let Some(list) = used.as_deref_mut() {
                            list.push(Used {
                                field,
                                seed,
                                weight: lambda,
                            });
                        }
                    }
                }
                Event::Subtract { other, weight } => {
                    if !arith.is_zero(lambda) {
                        row_weight[other as usize] =
                            arith.sub_mul(row_weight[other as usize], weight, lambda);
                    }
                }
            }
        }
        for &column in &front.columns {
            if self.parameter_of[column as usize] < 0
                && !arith.is_zero(arith.settle(weights[column as usize]))
            {
                return Err(SolverError::Certification(
                    "a front leaves a weight on a column it solves".into(),
                ));
            }
        }
        Ok(())
    }

    /// Inverse of the matrix of the late relations, and the report.
    fn finish(&mut self) -> Result<(), SolverError> {
        let arith = self.arith.clone();
        let count = self.late.len();
        // Two matrices: rows `late i`, columns `pivot j`.
        let mut matrix: Vec<Vec<Fe>> = self
            .late
            .iter()
            .map(|late| {
                let mut row = self
                    .late
                    .iter()
                    .map(|other| late.raw.get(other.pivot).copied().unwrap_or(arith.zero()))
                    .collect::<Vec<_>>();
                row.resize(count, arith.zero());
                row
            })
            .collect();
        for (position, row) in matrix.iter_mut().enumerate() {
            row.extend((0..count).map(|c| {
                if c == position {
                    arith.one()
                } else {
                    arith.zero()
                }
            }));
        }
        for column in 0..count {
            let pivot = (column..count)
                .find(|&row| !arith.is_zero(matrix[row][column]))
                .ok_or_else(|| internal("the late relations are dependent"))?;
            matrix.swap(column, pivot);
            let inverse = arith
                .inv(matrix[column][column])
                .ok_or_else(|| internal("pivot of the late relations"))?;
            arith.scale(&mut matrix[column], inverse);
            let pivot_row = matrix[column].clone();
            for (row, entries) in matrix.iter_mut().enumerate() {
                if row != column && !arith.is_zero(entries[column]) {
                    let factor = arith.neg(entries[column]);
                    arith.axpy(entries, &pivot_row, factor);
                }
            }
        }
        self.inverse = matrix
            .into_iter()
            .map(|row| row[count..].to_vec())
            .collect();
        let free = self.final_free();
        let mut report = LearnReport {
            columns: self.columns.count,
            relations: self.relations(),
            blocks: self.levels.iter().map(|level| level.blocks.len()).sum(),
            used_rows: self
                .levels
                .iter()
                .map(|level| {
                    level
                        .blocks
                        .iter()
                        .map(|block| block.rows.len())
                        .sum::<usize>()
                        + level.front.rows.len()
                })
                .sum(),
            front: self.report.front,
            free: Vec::new(),
            late: self.late.len(),
            parameters: self.parameters.len(),
            free_by_level: BTreeMap::new(),
        };
        for &column in &free {
            let (degree, state) = self.columns.level[column as usize];
            *report
                .free_by_level
                .entry((degree as usize, state as usize))
                .or_insert(0) += 1;
            report.free.push(powers_i16(
                &self.columns.powers[column as usize],
                self.bx.slots(),
            ));
        }
        for column in 0..self.columns.count {
            if !self.solved[column] && self.parameter_of[column] < 0 {
                return Err(internal("a column is neither solved nor a parameter"));
            }
        }
        self.report = report;
        Ok(())
    }

    fn relations(&self) -> usize {
        let seeds: usize = (0..=self.bx.rank() - self.rows.degree)
            .map(|degree| self.columns.monomials[degree].len() * self.bx.state_count())
            .sum();
        seeds * self.rows.fields.len()
    }

    // --------------------------------------------------------------- reduce

    /// Reduce a demand: a weighted sum of integrals of this sector (integrals of
    /// other sectors are passed through to the pushes). Coefficients are
    /// canonical residues modulo the prime of the point.
    ///
    /// An integral of the sector outside the box is an error: the box must be
    /// large enough for the demand.
    pub fn reduce(&self, demand: &[WeightedIntegral]) -> Result<SectorReduction, SolverError> {
        self.reduce_with(demand, false)
    }

    /// Reduce several demands with the same solution.
    pub fn reduce_all(
        &self,
        demands: &[Vec<WeightedIntegral>],
        multipliers: bool,
    ) -> Result<Vec<SectorReduction>, SolverError> {
        demands
            .iter()
            .map(|demand| self.reduce_with(demand, multipliers))
            .collect()
    }

    /// As [`Self::reduce`], and with `multipliers` also the relations that were
    /// used ([`SectorReduction::multipliers`]), for a certificate.
    pub fn reduce_with(
        &self,
        demand: &[WeightedIntegral],
        multipliers: bool,
    ) -> Result<SectorReduction, SolverError> {
        let arith = &self.arith;
        let input = |message: String| SolverError::InvalidInput(message);
        let mut weights = vec![arith.zero(); self.columns.count];
        let mut foreign: BTreeMap<u128, Fe> = BTreeMap::new();
        for (powers, coefficient) in demand {
            let mut packed = [0i8; MAX_SLOTS];
            if powers.len() != self.bx.slots() {
                return Err(input(format!(
                    "a demand integral has {} powers, not {}",
                    powers.len(),
                    self.bx.slots()
                )));
            }
            for (slot, &power) in powers.iter().enumerate() {
                if !(-30..=30).contains(&power) {
                    return Err(input(format!("the power {power} is out of range")));
                }
                packed[slot] = power as i8;
            }
            let value = arith.from_u64(*coefficient);
            match self.bx.place(&packed) {
                Ok(place) => {
                    let mut exponents = [0i8; MAX_SLOTS];
                    for (position, &slot) in self.bx.numerators().iter().enumerate() {
                        exponents[position] = -packed[slot];
                    }
                    let column = self.columns.column(place.degree, place.state, &exponents);
                    weights[column] = arith.add(weights[column], value);
                }
                Err(super::boxes::OutsideBox::OtherSector) => {
                    let entry = foreign.entry(pack(&packed)).or_insert(arith.zero());
                    *entry = arith.add(*entry, value);
                }
                Err(reason) => {
                    return Err(input(format!(
                        "a demand integral {powers:?} is outside the box of its sector ({reason:?})"
                    )));
                }
            }
        }
        let mut largest = vec![1i16; self.bx.slots()];
        for (&line, &power) in self.bx.dotted().iter().zip(self.bx.maxima()) {
            largest[line] = power as i16;
        }
        let shape = SweepShape::new(self.bx.slots(), &largest, &[])?;
        let plan = PushPlan::new(
            &self.bx,
            &self.rows.pinches,
            self.rows.cut_dotted,
            &shape,
            None,
        )?;
        let flat = self.reduce_weights(weights, &plan, multipliers)?;
        for (layout, array) in &flat.children {
            layout.visit(arith, array, |powers, value| {
                let entry = foreign.entry(pack(powers)).or_insert(arith.zero());
                *entry = arith.add(*entry, value);
            });
        }
        Ok(SectorReduction {
            masters: flat.masters,
            pushes: foreign
                .into_iter()
                .filter(|(_, value)| !arith.is_zero(*value))
                .map(|(key, value)| {
                    (
                        powers_i16(&unpack(key), self.bx.slots()),
                        arith.to_u64(value),
                    )
                })
                .collect(),
            pinched_terms: flat.pinched_terms,
            relations: flat.relations,
            multipliers: flat.multipliers,
        })
    }

    /// Reduce a demand given as a flat array of the layout of this sector.
    pub(super) fn reduce_flat(
        &self,
        layout: &Layout,
        demand: &[Fe],
        plan: &PushPlan,
        multipliers: bool,
    ) -> Result<FlatReduction, SolverError> {
        let arith = &self.arith;
        let mut weights = vec![arith.zero(); self.columns.count];
        for degree in 0..layout.degrees(demand.len()) {
            for (state, powers) in layout.states.iter().enumerate() {
                let piece = &demand[layout.piece(degree, state)];
                if piece.iter().all(|&value| arith.is_zero(value)) {
                    continue;
                }
                // The state of the box with these powers of its dotted lines;
                // the other lines must have power one.
                let mut own = [1u8; MAX_DOTTED];
                let mut inside = degree <= self.bx.rank();
                for (&line, &power) in layout.dotted.iter().zip(powers) {
                    match self.bx.dotted().iter().position(|&other| other == line) {
                        Some(position) => own[position] = power,
                        None => inside &= power == 1,
                    }
                }
                let target = self.bx.state_index(&own).filter(|_| inside);
                let Some(target) = target else {
                    return Err(SolverError::InvalidInput(format!(
                        "a demand of degree {degree} and powers {powers:?} of the lines {:?} is outside the box of its sector",
                        layout.dotted
                    )));
                };
                let start = self.columns.offsets[degree][target];
                weights[start..start + piece.len()].copy_from_slice(piece);
            }
        }
        self.reduce_weights(weights, plan, multipliers)
    }

    /// Reduce the weights of the columns of the box.
    fn reduce_weights(
        &self,
        start: Vec<Fe>,
        plan: &PushPlan,
        multipliers: bool,
    ) -> Result<FlatReduction, SolverError> {
        let arith = &self.arith;
        let started = Instant::now();
        // Two passes: the late relations first, then the rest.
        let mut weights: Vec<Deferred> =
            start.iter().map(|&weight| arith.deferred(weight)).collect();
        let mut used: Vec<Used> = Vec::new();
        if !self.late.is_empty() {
            let mut first = weights.clone();
            self.adjoint(&mut first, &mut None)?;
            let left: Vec<Fe> = self
                .late
                .iter()
                .map(|late| arith.settle(first[self.parameters[late.pivot] as usize]))
                .collect();
            let mut columns = Vec::new();
            for (index, late) in self.late.iter().enumerate() {
                // weight of the late relation
                let mut sum = arith.zero();
                for (left, row) in left.iter().zip(&self.inverse) {
                    sum = arith.add_mul(sum, *left, row[index]);
                }
                if arith.is_zero(sum) {
                    continue;
                }
                self.shift_columns(late.seed, false, &mut columns);
                self.subtract_relation(late.field, late.seed, sum, &columns, &mut weights);
                used.push(Used {
                    field: late.field,
                    seed: late.seed,
                    weight: sum,
                });
            }
        }
        self.adjoint(&mut weights, &mut Some(&mut used))?;
        let weights: Vec<Fe> = weights
            .into_iter()
            .map(|weight| arith.settle(weight))
            .collect();
        // Checks: no weight on a late pivot or a solved column.
        for late in &self.late {
            if !arith.is_zero(weights[self.parameters[late.pivot] as usize]) {
                return Err(SolverError::Certification(
                    "a late parameter is left in the reduction".into(),
                ));
            }
        }
        for (column, weight) in weights.iter().enumerate() {
            if self.solved[column] && !arith.is_zero(*weight) {
                return Err(SolverError::Certification(
                    "a solved column is left in the reduction".into(),
                ));
            }
        }
        // Independent of the adjoint: the demand and the masters agree on the
        // random solution of the box.
        let mut difference = arith.zero();
        for (column, value) in self.solution.iter().enumerate() {
            let a = arith.mul(start[column], *value);
            let b = arith.mul(weights[column], *value);
            difference = arith.add(difference, arith.sub(a, b));
        }
        if !arith.is_zero(difference) {
            return Err(SolverError::Certification(
                "the demand and its masters differ on a solution of the box".into(),
            ));
        }
        let adjoint_seconds = started.elapsed().as_secs_f64();
        let started = Instant::now();
        let (children, pinched_terms) = self.push(&used, plan)?;
        let push_seconds = started.elapsed().as_secs_f64();
        let mut masters: Vec<(u32, Vec<i16>, u64)> = Vec::new();
        for (column, weight) in weights.iter().enumerate() {
            if !arith.is_zero(*weight) {
                masters.push((
                    self.columns.hardness[column],
                    powers_i16(&self.columns.powers[column], self.bx.slots()),
                    arith.to_u64(*weight),
                ));
            }
        }
        masters.sort_by_key(|&(hardness, _, _)| std::cmp::Reverse(hardness));
        Ok(FlatReduction {
            masters: masters
                .into_iter()
                .map(|(_, powers, value)| (powers, value))
                .collect(),
            children,
            pinched_terms,
            relations: used.len(),
            multipliers: if multipliers {
                used.iter()
                    .map(|entry| Multiplier {
                        field: entry.field,
                        seed: powers_i16(
                            &bx_powers(&self.bx, entry.seed.state, self.monomial(entry.seed)),
                            self.bx.slots(),
                        ),
                        weight: arith.to_u64(entry.weight),
                    })
                    .collect()
            } else {
                Vec::new()
            },
            adjoint_seconds,
            push_seconds,
        })
    }

    /// Visit the pinched terms of the relation of `field` at `seed`:
    /// `(packed integral, coefficient)`, the pinching terms that pinch a cut
    /// line dropped.
    fn visit_pinched(&self, field: u32, seed: Seed, mut visit: impl FnMut(u128, Fe)) {
        let arith = &self.arith;
        let row = &self.rows.fields[field as usize];
        let state = self.bx.state(seed.state);
        let monomial = self.monomial(seed);
        let seed_key = pack(&bx_powers(&self.bx, seed.state, monomial));
        let mut part = |terms: &[(u32, Fe)], factor: Fe| {
            for &(pinch, coefficient) in terms {
                let pinch = &self.rows.pinches[pinch as usize];
                let mut pinched = pinch.pinched != 0;
                let mut dead = false;
                for (position, (&dots, &power)) in pinch.dots.iter().zip(state).enumerate() {
                    if dots >= power {
                        pinched = true;
                        dead |= self.rows.cut_dotted[position];
                    }
                }
                if !pinched || dead {
                    continue;
                }
                visit(
                    seed_key.wrapping_sub(pinch.delta),
                    arith.mul(factor, coefficient),
                );
            }
        };
        part(&row.pinch_constant, self.small[1]);
        for (position, terms) in row.fixed.pinch_powers.iter().enumerate() {
            part(terms, self.small[state[position] as usize]);
        }
        for (position, terms) in row.fixed.pinch_numerators.iter().enumerate() {
            let exponent = monomial[position];
            if exponent != 0 {
                part(terms, self.small[exponent as usize]);
            }
        }
    }

    /// All terms of one random relation of the box, as a demand that is zero:
    /// the in-sector terms and the pinched ones. The seed has a numerator of
    /// at most `degree` and at most the power `largest[slot]` of every line.
    pub(super) fn random_relation(
        &self,
        random: &mut impl Rng,
        degree: usize,
        largest: &[i16],
    ) -> Vec<WeightedIntegral> {
        let field = random.random_range(0..self.rows.fields.len() as u32);
        let degree = random.random_range(0..=degree.min(self.bx.rank() - self.rows.degree));
        let states: Vec<usize> = (0..self.bx.state_count())
            .filter(|&state| {
                self.bx
                    .dotted()
                    .iter()
                    .zip(self.bx.state(state))
                    .all(|(&line, &power)| i16::from(power) <= largest[line].max(1))
            })
            .collect();
        let seed = Seed {
            degree,
            state: states[random.random_range(0..states.len())],
            monomial: random.random_range(0..self.columns.monomials[degree].len()),
        };
        let arith = &self.arith;
        let mut terms: BTreeMap<u128, Fe> = BTreeMap::new();
        let mut columns = Vec::new();
        self.shift_columns(seed, false, &mut columns);
        self.visit_terms(field, seed, |shift, value| {
            let column = columns[shift as usize];
            if column >= 0 {
                let key = pack(&self.columns.powers[column as usize]);
                let entry = terms.entry(key).or_insert(arith.zero());
                *entry = arith.add(*entry, value);
            }
        });
        self.visit_pinched(field, seed, |key, value| {
            let entry = terms.entry(key).or_insert(arith.zero());
            *entry = arith.add(*entry, value);
        });
        terms
            .into_iter()
            .filter(|(_, value)| !arith.is_zero(*value))
            .map(|(key, value)| {
                (
                    powers_i16(&unpack(key), self.bx.slots()),
                    arith.to_u64(value),
                )
            })
            .collect()
    }
}

/// The component counts of the fields, to recognise them in a replay.
fn fields_sizes(fields: &TangentFields) -> Vec<u32> {
    fields
        .component_sizes()
        .into_iter()
        .map(|size| size as u32)
        .collect()
}

/// The first `slots` powers as `i16`.
fn powers_i16(powers: &Powers, slots: usize) -> Vec<i16> {
    powers[..slots]
        .iter()
        .map(|&power| i16::from(power))
        .collect()
}
