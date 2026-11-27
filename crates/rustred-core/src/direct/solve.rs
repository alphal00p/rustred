//! LEARN (top-down demand, per-sector seeds and pruning) and REPLAY (bottom-up numbers).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Instant;

use super::elim::Echelon;
use super::plan::{PLAN_VERSION, Plan, PlanBlock, PlanRow};
use super::system::{ModRows, System};
use super::{DirectError, Fe, Fp, FxMap, FxSet, Key, MAX_ARITY, Point, mask_text, peak_rss_bytes};

/// Which sectors get symmetry rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymmetryMode {
    None,
    /// The top sector only.
    Top,
    /// Every sector with verified automorphisms.
    All,
}

/// Options of [`learn`].
#[derive(Clone, Debug)]
pub struct LearnOptions {
    pub symmetry: SymmetryMode,
    /// A non-pivot integral counts as a master when its dots + rank is at most this (default 1), or when it is a
    /// preferred master. In a sector that has preferred masters, only those count.
    pub master_excess: u32,
    /// Preferred masters (ordered below every other integral of their sector).
    pub preferred: Vec<Key>,
    /// Widening steps of a sector's seed box after the demand's own box (at most 9).
    pub max_level: usize,
    /// At most this many seeds in one sector.
    pub max_seeds: usize,
    /// The smallest seed box of any sector (dots, rank, dots + rank), whatever its demand: a sector's masters are
    /// the non-pivot integrals of excess at most `master_excess` once at least this box is seeded, so that a dotted
    /// or numerator integral that IBP reduces to the corner is not taken for a master (default (1, 2, 3)).
    pub floor: (u32, u32, u32),
    /// How seeds follow the demand (default the staircase).
    pub seeds: SeedMode,
    /// Progress lines on stderr.
    pub verbose: bool,
}

impl Default for LearnOptions {
    fn default() -> Self {
        Self {
            symmetry: SymmetryMode::All,
            master_excess: 1,
            preferred: Vec::new(),
            max_level: 6,
            max_seeds: 5_000_000,
            floor: (1, 2, 3),
            seeds: SeedMode::Staircase,
            verbose: false,
        }
    }
}

/// A master of a solution: an integral of the family (a non-pivot column of its sector), or an object of the
/// sector server (`external_name` names it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MasterRef {
    Family(Key),
    External(u32),
}

/// The targets at one point: per target, its coefficient on each master (nonzero only, sorted by master).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Solution {
    pub point: Point,
    pub targets: Vec<Key>,
    pub coefficients: Vec<Vec<(MasterRef, u64)>>,
}

/// Serves the integrals demanded of a sector from outside (the table route at the same point).
pub trait SectorServer {
    /// For each key (all in sector `sector`), its value as a combination of external objects modulo `point.prime`.
    fn serve(
        &mut self,
        sector: u32,
        keys: &[Key],
        point: Point,
    ) -> Result<Vec<Vec<(u32, u64)>>, DirectError>;
    /// Text of an external object.
    fn external_name(&self, id: u32) -> String;
}

/// Sizes and times of one block.
#[derive(Clone, Debug, Default)]
pub struct BlockStats {
    pub sector: u32,
    pub lines: u32,
    pub served: bool,
    pub demand: usize,
    /// LEARN: seeds and widening level used; rows generated on the cut; columns; entries in; entries of the
    /// echelon form; multiply-adds; rows kept.
    pub seeds: usize,
    pub level: usize,
    pub rows: usize,
    pub columns: usize,
    pub nnz_in: u64,
    pub nnz_u: u64,
    pub ops: u64,
    pub kept: usize,
    pub masters: usize,
    pub seconds: f64,
}

/// LEARN statistics.
#[derive(Clone, Debug, Default)]
pub struct LearnStats {
    pub blocks: Vec<BlockStats>,
    pub seconds_top_down: f64,
    pub peak_rss: u64,
    pub replay: ReplayStats,
}

/// REPLAY statistics.
#[derive(Clone, Debug, Default)]
pub struct ReplayStats {
    pub blocks: usize,
    pub rows: usize,
    pub nnz_in: u64,
    pub nnz_u: u64,
    pub ops: u64,
    pub served_keys: usize,
    pub seconds: f64,
    pub seconds_served: f64,
    pub peak_rss: u64,
}

/// How a sector's seeds follow its demand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedMode {
    /// The bounding box of the demand (its largest dots, rank and dots + rank), widened by [`WIDEN`].
    Box,
    /// The demand's staircase: every (dots, rank) cell below a demanded cell shifted by [`STAIR`] (starting one dot
    /// and one rank below: an IBP row at a seed reaches one more dot and one more rank).
    Staircase,
}

/// Staircase widening steps: offsets (dots, rank) added to every demanded cell.
const STAIR: [(i32, i32); 8] = [(-1, -1), (0, 0), (1, 0), (1, 1), (2, 1), (2, 2), (3, 2), (3, 3)];

/// The (dots, rank) cells of the seeds at one staircase level: the down-closure of the demanded cells shifted by
/// `shift` (clamped at 0), and of the floor box.
fn staircase_cells(demand: &[(u32, u32)], shift: (i32, i32), floor: (u32, u32, u32)) -> Vec<(u32, u32)> {
    let mut tops: Vec<(u32, u32)> = demand
        .iter()
        .map(|&(d, r)| ((d as i32 + shift.0).max(0) as u32, (r as i32 + shift.1).max(0) as u32))
        .collect();
    tops.sort_unstable();
    tops.dedup();
    let dmax = tops.iter().map(|c| c.0).max().unwrap_or(0).max(floor.0);
    let rmax = tops.iter().map(|c| c.1).max().unwrap_or(0).max(floor.1);
    let mut cells = Vec::new();
    for d in 0..=dmax {
        for r in 0..=rmax {
            let in_floor = d <= floor.0 && r <= floor.1 && d + r <= floor.2;
            if in_floor || tops.iter().any(|&(td, tr)| d <= td && r <= tr) {
                cells.push((d, r));
            }
        }
    }
    cells
}

/// Every key with support exactly `mask`, exactly `dots` dots over its lines and exactly `rank` over the other slots.
pub fn keys_in_cell(mask: u32, n: usize, dots: u32, rank: u32) -> Vec<Key> {
    fn rec(slot: usize, n: usize, mask: u32, left: (u32, u32), cur: &mut Key, out: &mut Vec<Key>) {
        if slot == n {
            if left == (0, 0) {
                out.push(*cur);
            }
            return;
        }
        let (d, r) = left;
        if mask >> slot & 1 == 1 {
            for extra in 0..=d {
                cur.0[slot] = 1 + extra as i8;
                rec(slot + 1, n, mask, (d - extra, r), cur, out);
            }
        } else {
            for extra in 0..=r {
                cur.0[slot] = -(extra as i8);
                rec(slot + 1, n, mask, (d, r - extra), cur, out);
            }
        }
        cur.0[slot] = 0;
    }
    let mut out = Vec::new();
    let mut cur = Key::default();
    rec(0, n, mask, (dots, rank), &mut cur, &mut out);
    out
}

/// Seed-box widening steps (extra dots, extra rank, extra dots + rank) over the demand's own box.
const WIDEN: [(u32, u32, u32); 10] = [
    (0, 0, 0),
    (1, 0, 1),
    (1, 1, 1),
    (1, 1, 2),
    (2, 1, 2),
    (2, 2, 2),
    (2, 2, 3),
    (3, 2, 3),
    (3, 3, 3),
    (3, 3, 4),
];

/// The order inside one sector: larger = harder (eliminated first). Preferred masters are below everything else;
/// then dots + rank, rank, dots, the powers.
type Hardness = (u8, u32, u32, u32, [i8; MAX_ARITY]);

fn hardness(k: &Key, n: usize, preferred: &HashSet<Key>) -> Hardness {
    let (d, r) = k.dots_rank(n);
    (u8::from(!preferred.contains(k)), d + r, r, d, k.0)
}

/// Positions (0 = easiest) of `keys` under [`hardness`], offset by `base`.
fn positions(keys: &[Key], n: usize, preferred: &HashSet<Key>, base: u32) -> Vec<u32> {
    let mut order: Vec<u32> = (0..keys.len() as u32).collect();
    let hard: Vec<Hardness> = keys.iter().map(|k| hardness(k, n, preferred)).collect();
    order.sort_unstable_by(|&a, &b| hard[a as usize].cmp(&hard[b as usize]));
    let mut pos = vec![0u32; keys.len()];
    for (rank, &id) in order.iter().enumerate() {
        pos[id as usize] = base + rank as u32;
    }
    pos
}

/// Every key with support exactly `mask`: dots <= dmax over its lines, rank <= rmax over the other slots, and
/// dots + rank <= emax.
pub fn keys_in_box(mask: u32, n: usize, dmax: u32, rmax: u32, emax: u32) -> Vec<Key> {
    fn rec(
        slot: usize,
        n: usize,
        mask: u32,
        b: (u32, u32, u32),
        used: (u32, u32),
        cur: &mut Key,
        out: &mut Vec<Key>,
    ) {
        if slot == n {
            out.push(*cur);
            return;
        }
        let (dmax, rmax, emax) = b;
        let (d, r) = used;
        if mask >> slot & 1 == 1 {
            let room = (dmax - d).min(emax - d - r);
            for extra in 0..=room {
                cur.0[slot] = 1 + extra as i8;
                rec(slot + 1, n, mask, b, (d + extra, r), cur, out);
            }
        } else {
            let room = (rmax - r).min(emax - d - r);
            for extra in 0..=room {
                cur.0[slot] = -(extra as i8);
                rec(slot + 1, n, mask, b, (d, r + extra), cur, out);
            }
        }
        cur.0[slot] = 0;
    }
    let mut out = Vec::new();
    let mut cur = Key::default();
    rec(0, n, mask, (dmax, rmax, emax), (0, 0), &mut cur, &mut out);
    out
}

fn symmetry_for(mode: SymmetryMode, mask: u32, top: u32) -> bool {
    match mode {
        SymmetryMode::None => false,
        SymmetryMode::Top => mask == top,
        SymmetryMode::All => true,
    }
}

/// One sector of the top-down pass.
struct SectorLearn<'a> {
    system: &'a System,
    mr: &'a ModRows,
    d: Fe,
    n: usize,
    mask: u32,
    preferred: HashSet<Key>,
    strict: bool,
    excess: u32,
    ids: FxMap<Key, u32>,
    keys: Vec<Key>,
    pos: Vec<u32>,
    ech: Echelon,
    specs: Vec<PlanRow>,
    seeds: FxSet<Key>,
    sym_pairs: FxSet<(Key, Key)>,
    rows_generated: usize,
    nnz_in: u64,
}

impl SectorLearn<'_> {
    fn master_like(&self, k: &Key) -> bool {
        if self.strict {
            return self.preferred.contains(k);
        }
        if self.preferred.contains(k) {
            return true;
        }
        let (d, r) = k.dots_rank(self.n);
        d + r <= self.excess
    }

    fn id(&mut self, k: Key) -> u32 {
        if let Some(&id) = self.ids.get(&k) {
            return id;
        }
        let id = self.keys.len() as u32;
        self.keys.push(k);
        self.ids.insert(k, id);
        id
    }

    /// Rows of the new seeds on this sector's maximal cut (sub-sector terms dropped), eliminated.
    fn add_seeds(&mut self, seeds: &[Key], symmetry: bool) -> Result<(), DirectError> {
        let fp = self.mr.fp.clone();
        let mut fresh: Vec<(PlanRow, Vec<(Key, Fe)>)> = Vec::new();
        let mut buf: Vec<(Key, Fe)> = Vec::new();
        let actions = if symmetry {
            self.system.actions(self.mask)
        } else {
            std::sync::Arc::new(Vec::new())
        };
        for seed in seeds {
            if !self.seeds.insert(*seed) {
                continue;
            }
            let pw = self.mr.powers(seed, self.d);
            for src in 0..self.mr.rows() {
                buf.clear();
                self.mr.eval(src, seed, &pw, &mut buf)?;
                let cut: Vec<(Key, Fe)> = buf
                    .iter()
                    .filter(|(k, _)| k.support(self.n) == self.mask)
                    .copied()
                    .collect();
                if !cut.is_empty() {
                    fresh.push((
                        PlanRow::Ibp {
                            seed: *seed,
                            source: src as u32,
                            pivot: Key::default(),
                        },
                        cut,
                    ));
                }
            }
            for action in actions.iter() {
                let Some((b, negative)) = self.system.image(action, seed) else {
                    continue;
                };
                if b == *seed && !negative {
                    continue;
                }
                if b.support(self.n) != self.mask {
                    continue;
                }
                let pair = if *seed <= b { (*seed, b) } else { (b, *seed) };
                if !self.sym_pairs.insert(pair) {
                    continue;
                }
                let row = if b == *seed {
                    vec![(*seed, fp.element(2))]
                } else {
                    vec![
                        (*seed, fp.one()),
                        (b, if negative { fp.one() } else { fp.neg(fp.one()) }),
                    ]
                };
                fresh.push((
                    PlanRow::Sym {
                        a: *seed,
                        b,
                        negative,
                        pivot: Key::default(),
                    },
                    row,
                ));
            }
        }
        // intern, then positions for every column (relative order of old columns unchanged)
        let mut mapped: Vec<(PlanRow, Vec<(u32, Fe)>)> = Vec::with_capacity(fresh.len());
        for (spec, row) in fresh {
            let entries: Vec<(u32, Fe)> = row.into_iter().map(|(k, v)| (self.id(k), v)).collect();
            mapped.push((spec, entries));
        }
        self.pos = positions(&self.keys, self.n, &self.preferred, 0);
        self.ech.grow(self.keys.len());
        // easiest leading column first, shorter first
        let pos = &self.pos;
        mapped.sort_by_key(|(_, e)| {
            let lead = e.iter().map(|&(c, _)| pos[c as usize]).max().unwrap_or(0);
            (lead, e.len())
        });
        for (spec, entries) in mapped {
            self.rows_generated += 1;
            self.nnz_in += entries.len() as u64;
            let origin = self.specs.len() as u32;
            self.specs.push(spec);
            self.ech.add(origin, &entries, &self.pos);
        }
        Ok(())
    }

    /// Back-substitute `demand`: (the integrals that still reach a non-master, visited pivot rows, masters used).
    fn closure(&mut self, demand: &[Key]) -> (Vec<Key>, Vec<u32>, BTreeSet<Key>) {
        let mut open = Vec::new();
        let mut visited = Vec::new();
        let mut masters = BTreeSet::new();
        for x in demand {
            let ok = match self.ids.get(x).copied() {
                Some(cx) => {
                    let residual = self.ech.back(cx, &self.pos, Some(&mut visited));
                    let mut ok = true;
                    for (c, _) in residual {
                        let k = self.keys[c as usize];
                        if self.master_like(&k) {
                            masters.insert(k);
                        } else {
                            ok = false;
                        }
                    }
                    ok
                }
                None => {
                    let ok = self.master_like(x);
                    if ok {
                        masters.insert(*x);
                    }
                    ok
                }
            };
            if !ok {
                open.push(*x);
            }
        }
        (open, visited, masters)
    }
}

/// LEARN at `point`: the plan of `targets`, the solution at `point` (by a replay of the plan) and statistics.
/// `served(sector)` says which sectors go to `server` instead of seeds (never the top sector of a target).
pub fn learn(
    system: &System,
    targets: &[Key],
    point: Point,
    options: &LearnOptions,
    served: &dyn Fn(u32) -> bool,
    server: Option<&mut dyn SectorServer>,
) -> Result<(Plan, Solution, LearnStats), DirectError> {
    let n = system.arity();
    let top = system.top();
    let fp = Fp::new(point.prime);
    let mr = system.modular(&fp);
    let d = fp.element(point.d);
    let t0 = Instant::now();
    let preferred_all: HashSet<Key> = options.preferred.iter().copied().collect();
    // demand per sector, insertion ordered
    let mut demand: BTreeMap<u32, (Vec<Key>, FxSet<Key>)> = BTreeMap::new();
    let add_demand = |demand: &mut BTreeMap<u32, (Vec<Key>, FxSet<Key>)>, k: Key| {
        let s = k.support(n);
        let e = demand.entry(s).or_default();
        if e.1.insert(k) {
            e.0.push(k);
        }
    };
    for t in targets {
        let s = t.support(n);
        if s & !top != 0 {
            return Err(DirectError::Input(format!(
                "target {} has a positive power outside the family's lines",
                t.text(n)
            )));
        }
        if t.0[n..].iter().any(|&v| v != 0) {
            return Err(DirectError::Input(format!(
                "target {t:?} has more slots than the family"
            )));
        }
        if !system.is_zero(s) {
            add_demand(&mut demand, *t);
        }
    }
    let mut stats = LearnStats::default();
    let mut blocks: Vec<PlanBlock> = Vec::new();
    loop {
        // the pending sector with the most lines
        let Some(&mask) = demand
            .keys()
            .max_by_key(|&&m| (m.count_ones(), std::cmp::Reverse(m)))
        else {
            break;
        };
        let (dem, _) = demand.remove(&mask).expect("pending sector");
        let ts = Instant::now();
        let mut bs = BlockStats {
            sector: mask,
            lines: mask.count_ones(),
            demand: dem.len(),
            ..Default::default()
        };
        let is_target_sector = targets.iter().any(|t| t.support(n) == mask);
        if served(mask) && !is_target_sector {
            bs.served = true;
            bs.seconds = ts.elapsed().as_secs_f64();
            stats.blocks.push(bs);
            blocks.push(PlanBlock {
                sector: mask,
                served: true,
                demand: dem,
                rows: Vec::new(),
                masters: Vec::new(),
            });
            continue;
        }
        let preferred: HashSet<Key> = preferred_all
            .iter()
            .filter(|k| k.support(n) == mask)
            .copied()
            .collect();
        let mut sl = SectorLearn {
            system,
            mr: &mr,
            d,
            n,
            mask,
            strict: !preferred.is_empty(),
            preferred,
            excess: options.master_excess,
            ids: FxMap::default(),
            keys: Vec::new(),
            pos: Vec::new(),
            ech: Echelon::new(fp.clone(), true),
            specs: Vec::new(),
            seeds: FxSet::default(),
            sym_pairs: FxSet::default(),
            rows_generated: 0,
            nnz_in: 0,
        };
        let (mut dm, mut rm, mut em) = (0u32, 0u32, 0u32);
        let mut cells: Vec<(u32, u32)> = Vec::new();
        for k in &dem {
            let (a, b) = k.dots_rank(n);
            dm = dm.max(a);
            rm = rm.max(b);
            em = em.max(a + b);
            cells.push((a, b));
        }
        cells.sort_unstable();
        cells.dedup();
        dm = dm.max(options.floor.0);
        rm = rm.max(options.floor.1);
        em = em.max(options.floor.2);
        let symmetry = symmetry_for(options.symmetry, mask, top);
        let mut level = 0usize;
        let levels = match options.seeds {
            SeedMode::Box => WIDEN.len(),
            SeedMode::Staircase => STAIR.len(),
        };
        // integrals still open; a closed one stays closed when rows are added (a new pivot on a master-like column
        // is expressed through columns below it, which are master-like too), so each level re-checks only these
        let mut open_list: Vec<Key> = dem.clone();
        let (visited, masters) = loop {
            let (seeds, shape) = match options.seeds {
                SeedMode::Box => {
                    let (xd, xr, xe) = WIDEN[level];
                    (
                        keys_in_box(mask, n, dm + xd, rm + xr, em + xe),
                        format!("box ({},{},{})", dm + xd, rm + xr, em + xe),
                    )
                }
                SeedMode::Staircase => {
                    let shift = STAIR[level];
                    let cs = staircase_cells(&cells, shift, options.floor);
                    let mut seeds = Vec::new();
                    for &(d, r) in &cs {
                        seeds.extend(keys_in_cell(mask, n, d, r));
                        if seeds.len() > options.max_seeds {
                            break;
                        }
                    }
                    let maxd = cs.iter().map(|c| c.0).max().unwrap_or(0);
                    let maxr = cs.iter().map(|c| c.1).max().unwrap_or(0);
                    (seeds, format!("staircase shift {shift:?} ({} cells, dots <= {maxd}, rank <= {maxr})", cs.len()))
                }
            };
            if seeds.len() > options.max_seeds {
                return Err(DirectError::NotClosed {
                    sector: mask_text(mask, n),
                    integral: open_list.first().map(|k| k.text(n)).unwrap_or_default(),
                    open: open_list.len(),
                    bound: format!("max_seeds {} ({shape} has more seeds)", options.max_seeds),
                });
            }
            sl.add_seeds(&seeds, symmetry)?;
            open_list = sl.closure(&open_list).0;
            let open = open_list.len();
            let first = open_list.first().copied();
            if options.verbose {
                eprintln!(
                    "[direct] sector {} ({} lines) demand {} (dots <= {dm}, rank <= {rm}) level {level} {shape} seeds {} rows {} cols {} U {} open {open} {:.2} s",
                    mask_text(mask, n),
                    mask.count_ones(),
                    dem.len(),
                    sl.seeds.len(),
                    sl.rows_generated,
                    sl.keys.len(),
                    sl.ech.nnz(),
                    ts.elapsed().as_secs_f64()
                );
            }
            if open == 0 {
                let (_, visited, masters) = sl.closure(&dem);
                break (visited, masters);
            }
            if level + 1 >= levels.min(options.max_level + 1) {
                return Err(DirectError::NotClosed {
                    sector: mask_text(mask, n),
                    integral: first.map(|k| k.text(n)).unwrap_or_default(),
                    open,
                    bound: format!("widening level {level}: {shape}, {} seeds", sl.seeds.len()),
                });
            }
            level += 1;
        };
        // keep the rows the demand uses, in elimination order, with their pivots
        let needed = sl.ech.needed(&visited);
        let mut kept: Vec<(u32, Key)> = needed
            .iter()
            .map(|&r| {
                (
                    sl.ech.origin(r as usize),
                    sl.keys[sl.ech.lead(r as usize) as usize],
                )
            })
            .collect();
        kept.sort_unstable_by_key(|x| x.0);
        let mut rows: Vec<PlanRow> = Vec::with_capacity(kept.len());
        let mut buf: Vec<(Key, Fe)> = Vec::new();
        for (origin, pivot_key) in kept {
            let mut spec = sl.specs[origin as usize].clone();
            match &mut spec {
                PlanRow::Ibp {
                    seed,
                    source,
                    pivot,
                } => {
                    *pivot = pivot_key;
                    // the sub-sector terms of a kept row are demanded of their sectors
                    let pw = mr.powers(seed, d);
                    buf.clear();
                    mr.eval(*source as usize, seed, &pw, &mut buf)?;
                    for (k, _) in &buf {
                        let s = k.support(n);
                        if s != mask && !system.is_zero(s) {
                            add_demand(&mut demand, *k);
                        }
                    }
                }
                PlanRow::Sym { pivot, .. } => *pivot = pivot_key,
            }
            rows.push(spec);
        }
        bs.seeds = sl.seeds.len();
        bs.level = level;
        bs.rows = sl.rows_generated;
        bs.columns = sl.keys.len();
        bs.nnz_in = sl.nnz_in;
        bs.nnz_u = sl.ech.nnz() as u64;
        bs.ops = sl.ech.ops + sl.ech.back_ops;
        bs.kept = rows.len();
        bs.masters = masters.len();
        bs.seconds = ts.elapsed().as_secs_f64();
        stats.blocks.push(bs);
        blocks.push(PlanBlock {
            sector: mask,
            served: false,
            demand: dem,
            rows,
            masters: masters.into_iter().collect(),
        });
    }
    stats.seconds_top_down = t0.elapsed().as_secs_f64();
    blocks.reverse();
    let mut preferred: Vec<Key> = options.preferred.clone();
    preferred.sort_unstable();
    preferred.dedup();
    let plan = Plan {
        family: system.name().to_string(),
        arity: n,
        top,
        source_rows: system.source_rows(),
        targets: targets.to_vec(),
        preferred,
        master_excess: options.master_excess,
        learned_at: point,
        blocks,
    };
    let (solution, replay_stats) = replay(system, &plan, point, server)?;
    stats.replay = replay_stats;
    stats.peak_rss = peak_rss_bytes();
    Ok((plan, solution, stats))
}

/// REPLAY `plan` at `point`: the plan's rows, in order, with its pivots; no search. Served blocks go to `server`.
pub fn replay(
    system: &System,
    plan: &Plan,
    point: Point,
    mut server: Option<&mut dyn SectorServer>,
) -> Result<(Solution, ReplayStats), DirectError> {
    let n = system.arity();
    if plan.arity != n || plan.source_rows != system.source_rows() || plan.top != system.top() {
        return Err(DirectError::Input(format!(
            "plan of {} (arity {}, {} source rows) does not fit family {} (arity {n}, {} source rows)",
            plan.family,
            plan.arity,
            plan.source_rows,
            system.name(),
            system.source_rows()
        )));
    }
    let _ = PLAN_VERSION;
    let t0 = Instant::now();
    let fp = Fp::new(point.prime);
    let mr = system.modular(&fp);
    let d = fp.element(point.d);
    let preferred: HashSet<Key> = plan.preferred.iter().copied().collect();
    let mut stats = ReplayStats::default();
    let mut sols: FxMap<Key, Vec<(MasterRef, Fe)>> = FxMap::default();
    let mut buf: Vec<(Key, Fe)> = Vec::new();
    for block in &plan.blocks {
        stats.blocks += 1;
        let mask = block.sector;
        if block.served {
            let ts = Instant::now();
            let server = server.as_deref_mut().ok_or_else(|| {
                DirectError::Server(format!(
                    "the plan serves sector {} but no server was given",
                    mask_text(mask, n)
                ))
            })?;
            let values = server.serve(mask, &block.demand, point)?;
            if values.len() != block.demand.len() {
                return Err(DirectError::Server("wrong number of answers".into()));
            }
            for (k, v) in block.demand.iter().zip(values) {
                let sol: Vec<(MasterRef, Fe)> = v
                    .into_iter()
                    .map(|(id, c)| (MasterRef::External(id), fp.element(c)))
                    .filter(|(_, c)| !fp.is_zero(*c))
                    .collect();
                sols.insert(*k, sol);
            }
            stats.served_keys += block.demand.len();
            stats.seconds_served += ts.elapsed().as_secs_f64();
            continue;
        }
        // local columns: sector integrals, then masters of the sub-sectors
        let mut sids: FxMap<Key, u32> = FxMap::default();
        let mut skeys: Vec<Key> = Vec::new();
        let mut mids: FxMap<MasterRef, u32> = FxMap::default();
        let mut mrefs: Vec<MasterRef> = Vec::new();
        // rows in two id spaces first (sector ids, master ids tagged with the high bit)
        const MBIT: u32 = 1 << 31;
        let mut rows: Vec<Vec<(u32, Fe)>> = Vec::with_capacity(block.rows.len());
        let mut acc: FxMap<u32, Fe> = FxMap::default();
        for row in &block.rows {
            buf.clear();
            match row {
                PlanRow::Ibp { seed, source, .. } => {
                    let pw = mr.powers(seed, d);
                    mr.eval(*source as usize, seed, &pw, &mut buf)?;
                }
                PlanRow::Sym { a, b, negative, .. } => {
                    if a == b {
                        buf.push((*a, fp.element(2)));
                    } else {
                        buf.push((*a, fp.one()));
                        buf.push((*b, if *negative { fp.one() } else { fp.neg(fp.one()) }));
                    }
                }
            }
            acc.clear();
            for &(k, v) in &buf {
                let s = k.support(n);
                if s == mask {
                    let id = *sids.entry(k).or_insert_with(|| {
                        skeys.push(k);
                        skeys.len() as u32 - 1
                    });
                    let e = acc.entry(id).or_insert_with(|| fp.zero());
                    *e = fp.add(*e, v);
                } else if system.is_zero(s) {
                    continue;
                } else {
                    let sol = sols.get(&k).ok_or_else(|| {
                        DirectError::Input(format!(
                            "plan defect: {} (sector {}) is used by a row of sector {} but was not solved before it",
                            k.text(n),
                            mask_text(s, n),
                            mask_text(mask, n)
                        ))
                    })?;
                    for &(m, c) in sol {
                        let id = *mids.entry(m).or_insert_with(|| {
                            mrefs.push(m);
                            mrefs.len() as u32 - 1
                        });
                        let e = acc.entry(id | MBIT).or_insert_with(|| fp.zero());
                        *e = fp.add(*e, fp.mul(v, c));
                    }
                }
            }
            let mut r: Vec<(u32, Fe)> = acc
                .iter()
                .filter(|(_, v)| !fp.is_zero(**v))
                .map(|(&c, &v)| (c, v))
                .collect();
            r.sort_unstable_by_key(|x| x.0);
            rows.push(r);
        }
        // one id space: masters 0..M (lowest positions, in MasterRef order), sector integrals M.. by hardness
        let nm = mrefs.len() as u32;
        let mut morder: Vec<u32> = (0..nm).collect();
        morder.sort_unstable_by_key(|&i| mrefs[i as usize]);
        let mut pos: Vec<u32> = vec![0; nm as usize];
        for (rank, &i) in morder.iter().enumerate() {
            pos[i as usize] = rank as u32;
        }
        pos.extend(positions(&skeys, n, &preferred, nm));
        let local = |c: u32| -> u32 { if c & MBIT != 0 { c & !MBIT } else { c + nm } };
        let mut ech = Echelon::new(fp.clone(), false);
        ech.grow(nm as usize + skeys.len());
        for (i, (row, spec)) in rows.iter().zip(&block.rows).enumerate() {
            let entries: Vec<(u32, Fe)> = row.iter().map(|&(c, v)| (local(c), v)).collect();
            stats.nnz_in += entries.len() as u64;
            let pivot = ech.add(i as u32, &entries, &pos);
            let want = sids.get(spec.pivot()).map(|&id| id + nm);
            if pivot.is_none() || pivot != want {
                return Err(DirectError::Unlucky(format!(
                    "sector {} row {i}: pivot {} expected {}",
                    mask_text(mask, n),
                    pivot
                        .map(|c| {
                            if c < nm {
                                format!("master {:?}", mrefs[c as usize])
                            } else {
                                skeys[(c - nm) as usize].text(n)
                            }
                        })
                        .unwrap_or_else(|| "none (dependent)".into()),
                    spec.pivot().text(n)
                )));
            }
        }
        stats.rows += block.rows.len();
        for x in &block.demand {
            let sol: Vec<(MasterRef, Fe)> = match sids.get(x) {
                Some(&id) => ech
                    .back(id + nm, &pos, None)
                    .into_iter()
                    .map(|(c, v)| {
                        let m = if c < nm {
                            mrefs[c as usize]
                        } else {
                            MasterRef::Family(skeys[(c - nm) as usize])
                        };
                        (m, v)
                    })
                    .collect(),
                None => vec![(MasterRef::Family(*x), fp.one())],
            };
            sols.insert(*x, sol);
        }
        stats.nnz_u += ech.nnz() as u64;
        stats.ops += ech.ops + ech.back_ops;
    }
    let mut coefficients = Vec::with_capacity(plan.targets.len());
    for t in &plan.targets {
        let s = t.support(n);
        let mut c: Vec<(MasterRef, u64)> = if system.is_zero(s) {
            Vec::new()
        } else {
            sols.get(t)
                .ok_or_else(|| DirectError::Input(format!("plan defect: target {} unsolved", t.text(n))))?
                .iter()
                .map(|&(m, v)| (m, fp.value(v)))
                .filter(|(_, v)| *v != 0)
                .collect()
        };
        c.sort_unstable_by_key(|x| x.0);
        coefficients.push(c);
    }
    stats.seconds = t0.elapsed().as_secs_f64();
    stats.peak_rss = peak_rss_bytes();
    Ok((
        Solution {
            point,
            targets: plan.targets.clone(),
            coefficients,
        },
        stats,
    ))
}
