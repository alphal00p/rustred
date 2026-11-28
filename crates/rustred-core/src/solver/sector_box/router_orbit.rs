//! Symmetry routing that stays valid on cut regions.
//!
//! `G` is the group of verified self-maps of the top sector (the family's
//! automorphisms); each element acts on every integral of every subsector of
//! the top (lines permute, numerators expand through the verified affine
//! rows). Every nonzero sector is routed to the representative of its
//! `G`-orbit (lowest sector id) by the transport of one group element, and
//! every representative `R` gets the rows `I - T_g(I)` for the elements `g`
//! of its stabiliser in `G`.
//!
//! A region (`cuts`) restricts the router to the sectors that contain at
//! least one image `g(c)` of a given cut `c`: the union of the up-closures
//! of the `G`-orbit of the cuts. The region is `G`-stable, so every relation
//! the router emits maps the region onto itself; integrals of sectors
//! outside it are zero. On such a region the reduction gives, for every
//! master of the uncut basis whose sector lies in the region, its complete
//! uncut coefficient (the orbit-summed cut functional respects IBP and every
//! relation used, and kills the integrals outside the region).
//!
//! Basis cuts (`basis`, optional): a list of cuts whose `G`-orbits are the
//! CLASSES of a spanning set. Then the sector-symmetry census of the top's
//! subsectors is used as well, but only through maps that preserve every
//! class: a census route `S -> R` (composed with an element of `G` before and
//! a census automorphism of `R` after) is accepted when it sends every basis
//! cut inside `S` to a basis cut of the same class, and a census automorphism
//! of a representative only when it does so on `R`. Such maps send every
//! region built from whole classes onto itself (a subsector contains a cut of
//! a class iff its image does), so one basis serves the uncut run and every
//! class run of the spanning set; the remaining census maps are not used.
//!
//! Without cuts the router is the uncut router of the same basis.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock};

use crate::algebra::{Coefficient, CoefficientContext, ExactAlgebraLimits};
use crate::family::{IntegralFamily, IntegralKey};
use crate::sector::Mask;
use crate::sector::symmetry::integral_transport::{ExpansionLimits, Prepared};
use crate::sector::symmetry::{
    SectorSymmetryCensus, SectorSymmetryCensusControl, SectorSymmetryCensusOptions,
};
use crate::sector::zero::Analyzer;

use super::super::SolverError;
use super::router::{IdentityRouter, Route, SectorRouter, integral_bits, sector_bits};

/// Version of the router's routing policy (bound into its fingerprint).
pub const ORBIT_ROUTER_VERSION: &str = "rustred-sector-box-orbit-router-v2";

/// Largest automorphism group the router enumerates.
pub const MAX_ORBIT_GROUP_ORDER: usize = 100_000;

/// One group element: its action on slots (lines move, other slots stay)
/// and a word over the generators (applied left to right).
#[derive(Clone, Debug)]
struct Element {
    slots: Vec<usize>,
    word: Vec<usize>,
}

/// Closure of generator slot actions to the full group.
fn close_group(arity: usize, generators: &[Vec<usize>]) -> Result<Vec<Element>, SolverError> {
    let identity = Element {
        slots: (0..arity).collect(),
        word: Vec::new(),
    };
    let mut seen: HashMap<Vec<usize>, usize> = HashMap::from([(identity.slots.clone(), 0)]);
    let mut elements = vec![identity];
    let mut next = 0;
    while next < elements.len() {
        let element = elements[next].clone();
        next += 1;
        for (index, generator) in generators.iter().enumerate() {
            let slots: Vec<usize> = element.slots.iter().map(|&s| generator[s]).collect();
            if !seen.contains_key(&slots) {
                if elements.len() >= MAX_ORBIT_GROUP_ORDER {
                    return Err(SolverError::InvalidInput(format!(
                        "orbit router: automorphism group larger than {MAX_ORBIT_GROUP_ORDER}"
                    )));
                }
                let mut word = element.word.clone();
                word.push(index);
                seen.insert(slots.clone(), elements.len());
                elements.push(Element { slots, word });
            }
        }
    }
    Ok(elements)
}

/// Generator slot actions from a census class's line permutations (images of the representative's active slots).
fn generator_slots(
    arity: usize,
    representative: &Mask,
    images: &[Box<[usize]>],
) -> Vec<Vec<usize>> {
    let active: Vec<usize> = (0..arity)
        .filter(|&s| representative.active_bits()[s])
        .collect();
    images
        .iter()
        .map(|images| {
            let mut slots: Vec<usize> = (0..arity).collect();
            for (position, &image) in images.iter().enumerate() {
                slots[active[position]] = image;
            }
            slots
        })
        .collect()
}

/// How a sector is mapped onto its representative.
#[derive(Clone, Copy, Debug)]
enum Plan {
    /// The transport of one element of `G`.
    Group(usize),
    /// An element of `G`, then the census route of the image (unless the image is the census representative), then
    /// an element of the representative's census automorphism group (index into that class's elements).
    Census {
        group: usize,
        class: usize,
        automorphism: usize,
    },
}

/// The census part (basis cuts given).
struct CensusPart {
    census: Arc<SectorSymmetryCensus>,
    /// Every image of every basis cut (sector bits) -> class index.
    cut_class: HashMap<u64, usize>,
    /// Per census class: its automorphism group elements (words over the class's generators), built lazily.
    automorphisms: RwLock<HashMap<usize, Arc<Vec<Element>>>>,
}

/// [`SectorRouter`] over the automorphism group of the family's top sector
/// (and, with basis cuts, the class-preserving census maps), optionally
/// restricted to the region of a set of cuts.
pub struct OrbitRouter {
    family: Arc<IntegralFamily>,
    arity: usize,
    top: u64,
    zero: Arc<IdentityRouter>,
    generators: Vec<Arc<Prepared>>,
    elements: Vec<Element>,
    census: Option<CensusPart>,
    /// Distinct images `g(c)` of the cuts (sector bits); `None` = no region.
    region: Option<Vec<u64>>,
    /// solve-rank: symmetry only up to this numerator rank (`None`: all).
    /// An integral of higher rank is never routed (it stays a column of its
    /// own, to be reduced by seeds of its own sector) and gets no
    /// automorphism rows.
    max_rank: Option<i64>,
    /// solve-rank: automorphism rows only up to this numerator rank
    /// (`None`: all); routes are unaffected.
    max_automorphism_rank: Option<i64>,
    fingerprint: [u8; 32],
    one: Coefficient,
    /// Per sector: `None` zero or outside the region, else (representative, plan).
    sectors: RwLock<HashMap<u64, Option<(u64, Plan)>>>,
    routes: RwLock<HashMap<Vec<i64>, ExactRoute>>,
}

/// An exact route of one integral: `(representative integral, factor)` terms.
type ExactRoute = Vec<(Vec<i64>, Coefficient)>;

/// Transports of one self-map, as a word over the top generators.
type SelfMap = Vec<(Arc<Prepared>, ())>;

fn expansion_limits() -> ExpansionLimits {
    ExpansionLimits::default()
}

fn algebra_limits() -> ExactAlgebraLimits {
    ExpansionLimits::default().exact_algebra
}

fn solver_error(context: &str, error: impl std::fmt::Display) -> SolverError {
    SolverError::InvalidInput(format!("orbit router: {context}: {error}"))
}

fn accumulate(
    context: &CoefficientContext,
    terms: &mut BTreeMap<Vec<i64>, Coefficient>,
    key: Vec<i64>,
    value: &Coefficient,
) -> Result<(), SolverError> {
    let sum = match terms.get(&key) {
        Some(old) => context
            .try_add(old, value, algebra_limits())
            .map_err(|e| solver_error("accumulate", e))?,
        None => value.clone(),
    };
    if sum.is_zero() {
        terms.remove(&key);
    } else {
        terms.insert(key, sum);
    }
    Ok(())
}

fn mask_of(arity: usize, bits: u64) -> Result<Mask, SolverError> {
    Mask::try_new((0..arity).map(|slot| bits >> slot & 1 == 1)).map_err(|e| solver_error("mask", e))
}

impl OrbitRouter {
    /// The automorphism group of `top` (sector bits) and, with non-empty
    /// `cuts` (line sets as sector bits, each inside `top`), the region of
    /// their `G`-orbit. No census maps (see [`Self::with_basis`]).
    pub fn new(family: Arc<IntegralFamily>, top: u64, cuts: &[u64]) -> Result<Self, SolverError> {
        Self::with_basis(family, top, cuts, &[])
    }

    /// [`Self::new`] with basis cuts: their `G`-orbits are the classes that every accepted census map must preserve.
    /// The region's cuts must then be basis cuts (a region is a union of whole classes).
    pub fn with_basis(
        family: Arc<IntegralFamily>,
        top: u64,
        cuts: &[u64],
        basis: &[u64],
    ) -> Result<Self, SolverError> {
        let arity = family.denominator_count();
        if arity > 64 {
            return Err(SolverError::InvalidInput(
                "orbit router: more than 64 slots".into(),
            ));
        }
        let top_mask = mask_of(arity, top)?;
        let top_census = SectorSymmetryCensus::discover(
            family.clone(),
            [top_mask.clone()],
            SectorSymmetryCensusOptions::default(),
            &SectorSymmetryCensusControl::default(),
        )
        .map_err(|e| solver_error("top automorphisms", e))?;
        if !top_census.skips().is_empty() {
            return Err(SolverError::InvalidInput(format!(
                "orbit router: the top automorphism search skipped {} step(s); refusing an incomplete group",
                top_census.skips().len()
            )));
        }
        let class = top_census
            .classes()
            .first()
            .ok_or_else(|| SolverError::InvalidInput("orbit router: no top class".into()))?;
        let generators: Vec<Arc<Prepared>> = class.automorphisms().to_vec();
        let elements = close_group(
            arity,
            &generator_slots(arity, class.representative(), class.line_permutations()),
        )?;
        let image = |element: &Element, bits: u64| -> u64 {
            (0..arity)
                .filter(|&s| bits >> s & 1 == 1)
                .map(|s| 1u64 << element.slots[s])
                .sum()
        };
        let orbit_of =
            |cut: u64| -> BTreeSet<u64> { elements.iter().map(|e| image(e, cut)).collect() };
        for &cut in cuts.iter().chain(basis) {
            if cut == 0 || cut & !top != 0 {
                return Err(SolverError::InvalidInput(format!(
                    "orbit router: cut {cut:#b} is empty or not inside the top sector"
                )));
            }
        }
        let region = if cuts.is_empty() {
            None
        } else {
            let mut orbit = BTreeSet::new();
            for &cut in cuts {
                orbit.extend(orbit_of(cut));
            }
            // Keep the minimal cuts of the orbit (a superset adds nothing).
            let all: Vec<u64> = orbit.iter().copied().collect();
            let minimal: Vec<u64> = all
                .iter()
                .copied()
                .filter(|&c| !all.iter().any(|&o| o != c && o & !c == 0))
                .collect();
            Some(minimal)
        };
        let census = if basis.is_empty() {
            None
        } else {
            let mut cut_class: HashMap<u64, usize> = HashMap::new();
            let mut classes = 0usize;
            for &cut in basis {
                let orbit = orbit_of(cut);
                if orbit.iter().any(|c| cut_class.contains_key(c)) {
                    continue; // the same class given twice
                }
                for c in orbit {
                    cut_class.insert(c, classes);
                }
                classes += 1;
            }
            for &cut in cuts {
                if !cut_class.contains_key(&cut) {
                    return Err(SolverError::InvalidInput(format!(
                        "orbit router: the region cut {cut:#b} is not a basis cut (a region must be a union of basis classes)"
                    )));
                }
            }
            let analyzer = Analyzer::try_unrestricted(&family)
                .map_err(|e| solver_error("zero analyzer", e))?;
            let started = std::time::Instant::now();
            let census = SectorSymmetryCensus::discover_subsectors(
                family.clone(),
                &top_mask,
                &analyzer,
                SectorSymmetryCensusOptions::default(),
                &SectorSymmetryCensusControl::default(),
            )
            .map_err(|e| solver_error("census", e))?;
            if std::env::var_os("RUSTRED_SB_PROGRESS").is_some() {
                eprintln!(
                    "[sector-box] orbit router: census of the top's subsectors in {:.1} s ({} classes, {} skips)",
                    started.elapsed().as_secs_f64(),
                    census.classes().len(),
                    census.skips().len()
                );
            }
            Some(CensusPart {
                census: Arc::new(census),
                cut_class,
                automorphisms: RwLock::new(HashMap::new()),
            })
        };
        let mut hasher = blake3::Hasher::new();
        hasher.update(ORBIT_ROUTER_VERSION.as_bytes());
        hasher.update(&[0]);
        hasher.update(family.fingerprint().as_bytes());
        hasher.update(&top.to_le_bytes());
        hasher.update(&(elements.len() as u64).to_le_bytes());
        for element in &elements {
            for &s in &element.slots {
                hasher.update(&(s as u64).to_le_bytes());
            }
        }
        match &region {
            None => {
                hasher.update(b"uncut");
            }
            Some(cuts) => {
                hasher.update(&(cuts.len() as u64).to_le_bytes());
                for cut in cuts {
                    hasher.update(&cut.to_le_bytes());
                }
            }
        }
        match &census {
            None => {
                hasher.update(b"no-basis");
            }
            Some(part) => {
                let mut cuts: Vec<(u64, usize)> =
                    part.cut_class.iter().map(|(&c, &k)| (c, k)).collect();
                cuts.sort_unstable();
                hasher.update(&(cuts.len() as u64).to_le_bytes());
                for (cut, class) in cuts {
                    hasher.update(&cut.to_le_bytes());
                    hasher.update(&(class as u64).to_le_bytes());
                }
            }
        }
        let zero = IdentityRouter::shared(&family)?;
        Ok(Self {
            arity,
            top,
            zero,
            generators,
            elements,
            census,
            region,
            max_rank: None,
            max_automorphism_rank: None,
            fingerprint: *hasher.finalize().as_bytes(),
            one: family.coefficient_context().one(),
            family,
            sectors: RwLock::new(HashMap::new()),
            routes: RwLock::new(HashMap::new()),
        })
    }

    /// solve-rank: route and emit automorphism rows only for integrals of
    /// numerator rank at most `max_rank` (the sum of the negative powers);
    /// higher-rank integrals stay their own columns. Every relation the
    /// router emits stays an exact identity; integrals of rank above the
    /// threshold in routed sectors need seeds of their own sector (e.g.
    /// explicit seeds), else they remain unreduced. Bound into the
    /// fingerprint.
    pub fn with_max_rank(mut self, max_rank: Option<i64>) -> Self {
        if let Some(rank) = max_rank {
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"rustred-sector-box-orbit-router-max-rank-v1\0");
            hasher.update(&self.fingerprint);
            hasher.update(&rank.to_le_bytes());
            self.fingerprint = *hasher.finalize().as_bytes();
        }
        self.max_rank = max_rank;
        self
    }

    /// solve-rank: automorphism rows `I - T_g(I)` only for integrals of
    /// numerator rank at most `max_rank`; every integral is still routed.
    /// Dropping relations never changes a value; the representatives' own
    /// symmetry relations are then only imposed at low rank, where the
    /// masters are (T266: the top sector's rows cost 5,283 terms and 0.55 s
    /// per integral at rank 4, the routes 146 terms and 0.1 s). Bound into
    /// the fingerprint.
    pub fn with_max_automorphism_rank(mut self, max_rank: Option<i64>) -> Self {
        if let Some(rank) = max_rank {
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"rustred-sector-box-orbit-router-max-automorphism-rank-v1\0");
            hasher.update(&self.fingerprint);
            hasher.update(&rank.to_le_bytes());
            self.fingerprint = *hasher.finalize().as_bytes();
        }
        self.max_automorphism_rank = max_rank;
        self
    }

    /// solve-rank: the rank threshold of [`Self::with_max_rank`].
    pub fn max_rank(&self) -> Option<i64> {
        self.max_rank
    }

    fn above_max_rank(&self, key: &[i64]) -> bool {
        self.max_rank
            .is_some_and(|rank| key.iter().filter(|&&p| p < 0).map(|&p| -p).sum::<i64>() > rank)
    }

    /// Order of `G`.
    pub fn group_order(&self) -> usize {
        self.elements.len()
    }

    /// Slot action of every element of `G` (identity first).
    pub fn group_actions(&self) -> Vec<Vec<usize>> {
        self.elements.iter().map(|e| e.slots.clone()).collect()
    }

    /// The region's cuts (the minimal distinct images of the given cuts), or
    /// `None` for the uncut router.
    pub fn region_cuts(&self) -> Option<&[u64]> {
        self.region.as_deref()
    }

    /// Number of basis classes (0 without basis cuts: no census maps).
    pub fn basis_classes(&self) -> usize {
        self.census.as_ref().map_or(0, |part| {
            part.cut_class.values().collect::<BTreeSet<_>>().len()
        })
    }

    /// The top sector (bits).
    pub fn top(&self) -> u64 {
        self.top
    }

    /// Whether a sector (bits) lies in the region (always without cuts).
    pub fn in_region(&self, bits: u64) -> bool {
        match &self.region {
            None => true,
            Some(cuts) => cuts.iter().any(|&c| c & !bits == 0),
        }
    }

    /// Image of a sector under element `index` of `G`.
    fn image(&self, index: usize, bits: u64) -> u64 {
        let element = &self.elements[index];
        (0..self.arity)
            .filter(|&s| bits >> s & 1 == 1)
            .map(|s| 1u64 << element.slots[s])
            .sum()
    }

    /// The automorphism group elements of census class `class` (lazily closed).
    fn class_automorphisms(
        &self,
        part: &CensusPart,
        class: usize,
    ) -> Result<Arc<Vec<Element>>, SolverError> {
        if let Some(found) = part
            .automorphisms
            .read()
            .expect("orbit automorphism lock")
            .get(&class)
        {
            return Ok(found.clone());
        }
        let info = &part.census.classes()[class];
        let elements = Arc::new(close_group(
            self.arity,
            &generator_slots(self.arity, info.representative(), info.line_permutations()),
        )?);
        part.automorphisms
            .write()
            .expect("orbit automorphism lock")
            .insert(class, elements.clone());
        Ok(elements)
    }

    /// Whether the line map `map` (slot -> slot on the lines of `bits`) sends every basis cut inside `bits` to a
    /// basis cut of the same class.
    fn preserves_classes(
        &self,
        part: &CensusPart,
        bits: u64,
        map: &dyn Fn(usize) -> usize,
    ) -> bool {
        part.cut_class.iter().all(|(&cut, &class)| {
            if cut & !bits != 0 {
                return true;
            }
            let image: u64 = (0..self.arity)
                .filter(|&s| cut >> s & 1 == 1)
                .map(|s| 1u64 << map(s))
                .sum();
            part.cut_class.get(&image) == Some(&class)
        })
    }

    /// A class-preserving map of `bits` onto its census representative, if any.
    fn census_plan(
        &self,
        part: &CensusPart,
        bits: u64,
    ) -> Result<Option<(u64, Plan)>, SolverError> {
        let mask = mask_of(self.arity, bits)?;
        let Some(member) = part.census.member(&mask) else {
            return Ok(None);
        };
        let class = member.class();
        let representative = sector_bits_of_mask(member.representative());
        let automorphisms = self.class_automorphisms(part, class)?;
        for group in 0..self.elements.len() {
            let moved = self.image(group, bits);
            let moved_mask = mask_of(self.arity, moved)?;
            let Some(moved_member) = part.census.member(&moved_mask) else {
                continue;
            };
            if moved_member.class() != class {
                continue;
            }
            let route_axes: Option<Vec<Option<usize>>> = (moved != representative)
                .then(|| moved_member.route().active_target_axes().to_vec());
            for (index, automorphism) in automorphisms.iter().enumerate() {
                let map = |s: usize| -> usize {
                    let after_group = self.elements[group].slots[s];
                    let after_route = match &route_axes {
                        Some(axes) => axes[after_group].unwrap_or(after_group),
                        None => after_group,
                    };
                    automorphism.slots[after_route]
                };
                if self.preserves_classes(part, bits, &map) {
                    return Ok(Some((
                        representative,
                        Plan::Census {
                            group,
                            class,
                            automorphism: index,
                        },
                    )));
                }
            }
        }
        Ok(None)
    }

    /// `None` for a zero sector, a sector outside the top or outside the
    /// region; else the representative and the plan mapping the sector onto it.
    fn sector_state(&self, bits: u64) -> Result<Option<(u64, Plan)>, SolverError> {
        if let Some(&state) = self.sectors.read().expect("orbit sector lock").get(&bits) {
            return Ok(state);
        }
        let state = if bits == 0
            || bits & !self.top != 0
            || !self.in_region(bits)
            || self.zero.is_zero_bits(bits)?
        {
            None
        } else {
            let census = match &self.census {
                Some(part) => self.census_plan(part, bits)?,
                None => None,
            };
            match census {
                Some(found) => Some(found),
                None => {
                    let mut best = (bits, 0usize);
                    for index in 1..self.elements.len() {
                        let image = self.image(index, bits);
                        if image < best.0 {
                            best = (image, index);
                        }
                    }
                    Some((best.0, Plan::Group(best.1)))
                }
            }
        };
        self.sectors
            .write()
            .expect("orbit sector lock")
            .insert(bits, state);
        Ok(state)
    }

    /// `None` for a zero sector, a sector outside the top or outside the region; else its representative and
    /// an element of `G` (the plan's first map).
    pub fn orbit_representative(&self, bits: u64) -> Result<Option<(u64, usize)>, SolverError> {
        Ok(self.sector_state(bits)?.map(|(representative, plan)| {
            let group = match plan {
                Plan::Group(group) | Plan::Census { group, .. } => group,
            };
            (representative, group)
        }))
    }

    /// Self-maps of a representative used for automorphism rows: the stabiliser in `G` (as transports by words
    /// over the top generators) and, with basis cuts, the class-preserving census automorphisms.
    fn self_maps(&self, bits: u64) -> Result<Vec<SelfMap>, SolverError> {
        let mut out: Vec<SelfMap> = Vec::new();
        let mut seen: BTreeSet<Vec<usize>> = BTreeSet::new();
        for index in 1..self.elements.len() {
            if self.image(index, bits) == bits && seen.insert(self.elements[index].slots.clone()) {
                out.push(
                    self.elements[index]
                        .word
                        .iter()
                        .map(|&g| (self.generators[g].clone(), ()))
                        .collect(),
                );
            }
        }
        if let Some(part) = &self.census {
            let mask = mask_of(self.arity, bits)?;
            if let Some(member) = part.census.member(&mask)
                && member.is_representative()
            {
                let class = member.class();
                let generators = part.census.classes()[class].automorphisms();
                for element in self.class_automorphisms(part, class)?.iter().skip(1) {
                    let map = |s: usize| element.slots[s];
                    if self.preserves_classes(part, bits, &map)
                        && seen.insert(element.slots.clone())
                    {
                        out.push(
                            element
                                .word
                                .iter()
                                .map(|&g| (generators[g].clone(), ()))
                                .collect(),
                        );
                    }
                }
            }
        }
        Ok(out)
    }

    /// Exact transport of terms through a sequence of prepared maps (no routing).
    fn transport_chain(
        &self,
        mut terms: BTreeMap<Vec<i64>, Coefficient>,
        chain: &[&Prepared],
    ) -> Result<BTreeMap<Vec<i64>, Coefficient>, SolverError> {
        let context = self.family.coefficient_context();
        for prepared in chain {
            let mut next = BTreeMap::new();
            for (source, coefficient) in &terms {
                let source_key = IntegralKey::try_new(source.iter().copied())
                    .map_err(|e| solver_error("key", e))?;
                let transported = prepared
                    .transport(&source_key, expansion_limits())
                    .map_err(|e| solver_error("transport", e))?;
                for endpoint in transported.terms() {
                    let value = context
                        .try_mul(coefficient, endpoint.coefficient(), algebra_limits())
                        .map_err(|e| solver_error("transport coefficient", e))?;
                    accumulate(context, &mut next, endpoint.key().powers().to_vec(), &value)?;
                }
            }
            terms = next;
        }
        Ok(terms)
    }

    /// Exact transport of one integral along a sector's plan (no routing of the endpoints).
    fn transport_plan(
        &self,
        bits: u64,
        plan: Plan,
        key: &[i64],
    ) -> Result<BTreeMap<Vec<i64>, Coefficient>, SolverError> {
        let start = BTreeMap::from([(key.to_vec(), self.one.clone())]);
        match plan {
            Plan::Group(index) => {
                let chain: Vec<&Prepared> = self.elements[index]
                    .word
                    .iter()
                    .map(|&g| self.generators[g].as_ref())
                    .collect();
                self.transport_chain(start, &chain)
            }
            Plan::Census {
                group,
                class,
                automorphism,
            } => {
                let part = self.census.as_ref().expect("census plan without census");
                let mut chain: Vec<&Prepared> = self.elements[group]
                    .word
                    .iter()
                    .map(|&g| self.generators[g].as_ref())
                    .collect();
                let moved = self.image(group, bits);
                let moved_mask = mask_of(self.arity, moved)?;
                let member = part
                    .census
                    .member(&moved_mask)
                    .ok_or_else(|| solver_error("census", "member vanished"))?;
                if !member.is_representative() {
                    chain.push(member.route());
                }
                let automorphisms = self.class_automorphisms(part, class)?;
                let generators = part.census.classes()[class].automorphisms();
                for &g in &automorphisms[automorphism].word {
                    chain.push(generators[g].as_ref());
                }
                self.transport_chain(start, &chain)
            }
        }
    }

    /// Exact normal form: every term in a representative sector of the
    /// region; zero sectors and sectors outside the region dropped.
    fn normal_form(&self, key: &[i64]) -> Result<Vec<(Vec<i64>, Coefficient)>, SolverError> {
        let bits = key
            .iter()
            .enumerate()
            .filter(|(_, p)| **p > 0)
            .map(|(s, _)| 1u64 << s)
            .sum::<u64>();
        let Some((representative, plan)) = self.sector_state(bits)? else {
            return Ok(Vec::new());
        };
        if representative == bits || self.above_max_rank(key) {
            return Ok(vec![(key.to_vec(), self.one.clone())]);
        }
        if let Some(route) = self.routes.read().expect("orbit route lock").get(key) {
            return Ok(route.clone());
        }
        let context = self.family.coefficient_context();
        let mut out = BTreeMap::new();
        for (term, coefficient) in self.transport_plan(bits, plan, key)? {
            // A term of the representative sector itself is final; everything else is normalised again.
            let leaves = if integral_bits_of(&term) == representative {
                vec![(term.clone(), self.one.clone())]
            } else {
                self.normal_form(&term)?
            };
            for (leaf, factor) in leaves {
                let value = context
                    .try_mul(&coefficient, &factor, algebra_limits())
                    .map_err(|e| solver_error("route coefficient", e))?;
                accumulate(context, &mut out, leaf, &value)?;
            }
        }
        let out: Vec<(Vec<i64>, Coefficient)> = out.into_iter().collect();
        self.routes
            .write()
            .expect("orbit route lock")
            .insert(key.to_vec(), out.clone());
        Ok(out)
    }

    fn compact<const N: usize>(
        &self,
        terms: Vec<(Vec<i64>, Coefficient)>,
    ) -> Result<Route<N>, SolverError> {
        terms
            .into_iter()
            .map(|(key, coefficient)| {
                let mut powers = [0i16; N];
                for (slot, &p) in key.iter().enumerate() {
                    powers[slot] = i16::try_from(p)
                        .map_err(|_| solver_error("route", "power out of the compact range"))?;
                }
                Ok((powers, coefficient))
            })
            .collect()
    }
}

fn sector_bits_of_mask(mask: &Mask) -> u64 {
    mask.active_bits()
        .iter()
        .enumerate()
        .filter(|(_, active)| **active)
        .map(|(slot, _)| 1u64 << slot)
        .sum()
}

fn integral_bits_of(key: &[i64]) -> u64 {
    key.iter()
        .enumerate()
        .filter(|(_, p)| **p > 0)
        .map(|(s, _)| 1u64 << s)
        .sum()
}

impl<const N: usize> SectorRouter<N> for OrbitRouter {
    fn representative(&self, sector: &[bool; N]) -> Option<[bool; N]> {
        let bits = sector_bits(sector);
        match self.sector_state(bits) {
            Ok(None) => None,
            Ok(Some((representative, _))) => {
                Some(std::array::from_fn(|slot| representative >> slot & 1 == 1))
            }
            // A failed zero analysis is not a zero proof: keep the sector
            // (inside the region) as its own representative.
            Err(_) => self.in_region(bits).then_some(*sector),
        }
    }

    fn route(&self, n: &[i16; N]) -> Result<Route<N>, SolverError> {
        let key: Vec<i64> = n[..self.arity].iter().map(|&p| i64::from(p)).collect();
        let terms = self.normal_form(&key)?;
        self.compact(terms)
    }

    fn automorphism_rows(&self, n: &[i16; N]) -> Result<Vec<Route<N>>, SolverError> {
        let bits = integral_bits(n);
        match self.sector_state(bits)? {
            Some((representative, _)) if representative == bits => {}
            _ => return Ok(Vec::new()),
        }
        let context = self.family.coefficient_context();
        let key: Vec<i64> = n[..self.arity].iter().map(|&p| i64::from(p)).collect();
        let rank: i64 = key.iter().filter(|&&p| p < 0).map(|&p| -p).sum();
        if self.above_max_rank(&key) || self.max_automorphism_rank.is_some_and(|t| rank > t) {
            return Ok(Vec::new());
        }
        let mut rows: Vec<BTreeMap<Vec<i64>, Coefficient>> = Vec::new();
        for chain in self.self_maps(bits)? {
            let chain: Vec<&Prepared> = chain.iter().map(|(p, ())| p.as_ref()).collect();
            let image =
                self.transport_chain(BTreeMap::from([(key.clone(), self.one.clone())]), &chain)?;
            let mut row = BTreeMap::from([(key.clone(), self.one.clone())]);
            for (term, coefficient) in image {
                let negated = context
                    .try_neg(&coefficient, algebra_limits())
                    .map_err(|e| solver_error("row", e))?;
                accumulate(context, &mut row, term, &negated)?;
            }
            if !row.is_empty() && !rows.contains(&row) {
                rows.push(row);
            }
        }
        rows.into_iter()
            .map(|row| self.compact(row.into_iter().collect()))
            .collect()
    }

    fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    fn automorphism_bound(&self, sector: &[bool; N]) -> usize {
        self.self_maps(sector_bits(sector))
            .map_or(0, |maps| maps.len())
    }
}
