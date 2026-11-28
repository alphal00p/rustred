//! Symmetry routing by the family's automorphism group, valid on cut regions.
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
//! master of the uncut IBP + `G` basis whose sector lies in the region, its
//! complete uncut coefficient (the orbit-summed cut functional respects IBP
//! and `G` and kills the integrals outside the region). Sector maps that are
//! not induced by `G` (the pinched-graph classes of the census) are not used:
//! they need not map a region onto itself.
//!
//! Without cuts the router is the uncut IBP + `G` router.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock};

use crate::algebra::{Coefficient, CoefficientContext, ExactAlgebraLimits};
use crate::family::{IntegralFamily, IntegralKey};
use crate::sector::Mask;
use crate::sector::symmetry::integral_transport::{ExpansionLimits, Prepared};
use crate::sector::symmetry::{
    SectorSymmetryCensus, SectorSymmetryCensusControl, SectorSymmetryCensusOptions,
};

use super::super::SolverError;
use super::router::{IdentityRouter, Route, SectorRouter, integral_bits, sector_bits};

/// Version of the router's routing policy (bound into its fingerprint).
pub const ORBIT_ROUTER_VERSION: &str = "rustred-sector-box-orbit-router-v1";

/// Largest automorphism group the router enumerates.
pub const MAX_ORBIT_GROUP_ORDER: usize = 100_000;

/// One element of `G`: its action on slots (lines move, other slots stay)
/// and a word over the generators (applied left to right).
#[derive(Clone, Debug)]
struct Element {
    slots: Vec<usize>,
    word: Vec<usize>,
}

/// [`SectorRouter`] over the automorphism group of the family's top sector,
/// optionally restricted to the `G`-stable region of a set of cuts.
pub struct OrbitRouter {
    family: Arc<IntegralFamily>,
    arity: usize,
    top: u64,
    zero: Arc<IdentityRouter>,
    generators: Vec<Arc<Prepared>>,
    elements: Vec<Element>,
    /// Distinct images `g(c)` of the cuts (sector bits); `None` = no region.
    region: Option<Vec<u64>>,
    fingerprint: [u8; 32],
    one: Coefficient,
    /// Per sector: `None` zero or outside the region, else (representative,
    /// element mapping the sector onto it).
    sectors: RwLock<HashMap<u64, Option<(u64, usize)>>>,
    routes: RwLock<HashMap<Vec<i64>, Vec<(Vec<i64>, Coefficient)>>>,
}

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

impl OrbitRouter {
    /// The automorphism group of `top` (sector bits) and, with non-empty
    /// `cuts` (line sets as sector bits, each inside `top`), the region of
    /// their `G`-orbit.
    pub fn new(
        family: Arc<IntegralFamily>,
        top: u64,
        cuts: &[u64],
    ) -> Result<Self, SolverError> {
        let arity = family.denominator_count();
        if arity > 64 {
            return Err(SolverError::InvalidInput(
                "orbit router: more than 64 slots".into(),
            ));
        }
        let top_mask = Mask::try_new((0..arity).map(|slot| top >> slot & 1 == 1))
            .map_err(|e| solver_error("top", e))?;
        let census = SectorSymmetryCensus::discover(
            family.clone(),
            [top_mask],
            SectorSymmetryCensusOptions::default(),
            &SectorSymmetryCensusControl::default(),
        )
        .map_err(|e| solver_error("top automorphisms", e))?;
        if !census.skips().is_empty() {
            return Err(SolverError::InvalidInput(format!(
                "orbit router: the top automorphism search skipped {} step(s); refusing an incomplete group",
                census.skips().len()
            )));
        }
        let class = census
            .classes()
            .first()
            .ok_or_else(|| SolverError::InvalidInput("orbit router: no top class".into()))?;
        let top_slots: Vec<usize> = (0..arity).filter(|&s| top >> s & 1 == 1).collect();
        let generators: Vec<Arc<Prepared>> = class.automorphisms().to_vec();
        let mut generator_slots = Vec::with_capacity(generators.len());
        for images in class.line_permutations() {
            let mut slots: Vec<usize> = (0..arity).collect();
            for (position, &image) in images.iter().enumerate() {
                slots[top_slots[position]] = image;
            }
            generator_slots.push(slots);
        }
        // Closure: breadth-first products, elements keyed by their slot action.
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
            for (index, generator) in generator_slots.iter().enumerate() {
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
        let image = |element: &Element, bits: u64| -> u64 {
            (0..arity)
                .filter(|&s| bits >> s & 1 == 1)
                .map(|s| 1u64 << element.slots[s])
                .sum()
        };
        let region = if cuts.is_empty() {
            None
        } else {
            let mut orbit = BTreeSet::new();
            for &cut in cuts {
                if cut == 0 || cut & !top != 0 {
                    return Err(SolverError::InvalidInput(format!(
                        "orbit router: cut {cut:#b} is empty or not inside the top sector"
                    )));
                }
                for element in &elements {
                    orbit.insert(image(element, cut));
                }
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
        let zero = IdentityRouter::shared(&family)?;
        Ok(Self {
            arity,
            top,
            zero,
            generators,
            elements,
            region,
            fingerprint: *hasher.finalize().as_bytes(),
            one: family.coefficient_context().one(),
            family,
            sectors: RwLock::new(HashMap::new()),
            routes: RwLock::new(HashMap::new()),
        })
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

    /// Image of a sector under element `index`.
    fn image(&self, index: usize, bits: u64) -> u64 {
        let element = &self.elements[index];
        (0..self.arity)
            .filter(|&s| bits >> s & 1 == 1)
            .map(|s| 1u64 << element.slots[s])
            .sum()
    }

    /// `None` for a zero sector, a sector outside the top or outside the
    /// region; else the orbit representative and an element mapping onto it.
    pub fn orbit_representative(&self, bits: u64) -> Result<Option<(u64, usize)>, SolverError> {
        if let Some(&state) = self.sectors.read().expect("orbit sector lock").get(&bits) {
            return Ok(state);
        }
        let state = if bits == 0 || bits & !self.top != 0 || !self.in_region(bits) {
            None
        } else if self.zero.is_zero_bits(bits)? {
            None
        } else {
            let mut best = (bits, 0usize);
            for index in 1..self.elements.len() {
                let image = self.image(index, bits);
                if image < best.0 {
                    best = (image, index);
                }
            }
            Some(best)
        };
        self.sectors
            .write()
            .expect("orbit sector lock")
            .insert(bits, state);
        Ok(state)
    }

    /// Elements of the stabiliser of a sector, identity excluded.
    fn stabiliser(&self, bits: u64) -> Vec<usize> {
        (1..self.elements.len())
            .filter(|&index| self.image(index, bits) == bits)
            .collect()
    }

    /// Exact transport of one integral by element `index` (no routing).
    fn transport(
        &self,
        index: usize,
        key: &[i64],
    ) -> Result<BTreeMap<Vec<i64>, Coefficient>, SolverError> {
        let context = self.family.coefficient_context();
        let mut terms = BTreeMap::from([(key.to_vec(), self.one.clone())]);
        for &generator in &self.elements[index].word {
            let prepared = &self.generators[generator];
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

    /// Exact normal form: every term in a representative sector of the
    /// region; zero sectors and sectors outside the region dropped.
    fn normal_form(&self, key: &[i64]) -> Result<Vec<(Vec<i64>, Coefficient)>, SolverError> {
        let bits = key
            .iter()
            .enumerate()
            .filter(|(_, p)| **p > 0)
            .map(|(s, _)| 1u64 << s)
            .sum::<u64>();
        let Some((representative, element)) = self.orbit_representative(bits)? else {
            return Ok(Vec::new());
        };
        if representative == bits {
            return Ok(vec![(key.to_vec(), self.one.clone())]);
        }
        if let Some(route) = self.routes.read().expect("orbit route lock").get(key) {
            return Ok(route.clone());
        }
        let context = self.family.coefficient_context();
        let mut out = BTreeMap::new();
        for (term, coefficient) in self.transport(element, key)? {
            for (leaf, factor) in self.normal_form(&term)? {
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

impl<const N: usize> SectorRouter<N> for OrbitRouter {
    fn representative(&self, sector: &[bool; N]) -> Option<[bool; N]> {
        let bits = sector_bits(sector);
        match self.orbit_representative(bits) {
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
        match self.orbit_representative(bits)? {
            Some((representative, _)) if representative == bits => {}
            _ => return Ok(Vec::new()),
        }
        let context = self.family.coefficient_context();
        let key: Vec<i64> = n[..self.arity].iter().map(|&p| i64::from(p)).collect();
        let mut rows: Vec<BTreeMap<Vec<i64>, Coefficient>> = Vec::new();
        for element in self.stabiliser(bits) {
            let mut row = BTreeMap::from([(key.clone(), self.one.clone())]);
            for (term, coefficient) in self.transport(element, &key)? {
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
        self.stabiliser(sector_bits(sector)).len()
    }
}
