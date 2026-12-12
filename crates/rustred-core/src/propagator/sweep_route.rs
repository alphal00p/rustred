//! The facts a caller's sweep routing reads ([`PLibrary::sweep_route_facts`]):
//! cheap, read-only properties of a presentation and of a set of its keys,
//! so that a routing decision (tables or the tangent-field sweep) is
//! reproducible and testable without running either.
//!
//! The reachable table bytes follow the owner graph of the library, as the
//! sweep-vs-tables audit's `reach.py` computes it from the same two sources:
//! the census ([`PLibrary::census_compact`]: the owner class of every sector)
//! and the owners ([`PLibrary::owners`]: the edge maps of every class). The
//! classes reached from keys of a presentation `P` are the owners of the
//! sectors of `P` at or below a key's sector, closed under: a class reaches
//! the child presentations of its edge maps, and a reached presentation
//! reaches the owners of ALL its sectors. With a key in the top sector of `P`
//! this is exactly `reach.py`'s `reach(P)`; with keys in subsectors only it is
//! the same closure started from those subsectors. It over-approximates what
//! a walk of the keys can touch (the safe side for routing and for pruning);
//! no payload is read or decoded.

use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

use crate::family::IntegralKey;

use super::error::PError;
use super::library::PLibrary;
use super::sweep::{PSweepEstimate, PSweepFailureKind, PSweepOptions, PSweepRequest};
use super::{OwnerClassId, PresentationId};

/// What [`PLibrary::sweep_route_facts`] knows of a presentation and keys of it.
///
/// The key measures are those of the sweep-vs-tables audit (its
/// `estimate.jsonl`): over the distinct keys, `max_lines` is the most slots
/// at a positive power, `max_dots` the most `power - 1` summed over those
/// slots, `max_rank` the most `-power` summed over the slots at a negative
/// power (numerators). Without keys they are 0.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct PSweepRouteFacts {
    pub presentation: PresentationId,
    /// The name of the presentation's family (a top's name, e.g.
    /// `P62b7d0ea55c4864e_e13`, or a node's family).
    pub family_name: String,
    pub loops: usize,
    /// The eps units of the presentation's lines, summed (`n + j eps`: `j`).
    /// A presentation with any is not taken by the sweep.
    pub eps_units: usize,
    /// The sweep takes these keys in one request
    /// ([`PLibrary::sweep_supports_keys`]; without keys,
    /// [`PLibrary::sweep_supports`]).
    pub sweep_supported: bool,
    /// Why not, when [`Self::sweep_supported`] is false.
    pub unsupported: Option<String>,
    /// The distinct keys.
    pub keys: usize,
    pub max_lines: usize,
    pub max_dots: usize,
    pub max_rank: usize,
    /// The payload bytes of the reached owners that carry a payload (Custom
    /// tables and a Scheme owner's Custom fallback): the sum of
    /// [`CustomPayloadRef::len_hint`](super::programs::CustomPayloadRef::len_hint),
    /// the size of a payload file on disk (gzip) or of a payload in memory.
    /// A payload whose length is not known without reading it counts 0 and
    /// is counted in [`Self::unsized_tables`].
    pub table_bytes: u64,
    /// The reached owners that carry a payload.
    pub tables: usize,
    /// Of those, the payloads whose length is not known without reading
    /// them (not in [`Self::table_bytes`]).
    pub unsized_tables: usize,
    /// RustRed's sweep estimate ([`PLibrary::sweep_estimate`]) of one
    /// right-hand side holding every distinct key at weight one; filled only
    /// when asked for, when the sweep takes the keys and there is a key.
    pub estimate: Option<PSweepEstimate>,
    /// Why the estimate was asked for and not given: the sweep refused the
    /// request (e.g. a box beyond its solver).
    pub estimate_refusal: Option<String>,
}

/// The owner classes of the sectors of each presentation, distinct and
/// sorted, read from the census on a presentation's first use.
pub(super) struct PRouteClasses(Box<[OnceLock<Box<[OwnerClassId]>>]>);

impl PRouteClasses {
    fn new(presentations: usize) -> Self {
        Self((0..presentations).map(|_| OnceLock::new()).collect())
    }
}

/// The measures of one key: (lines, dots, rank).
fn key_measures(powers: &[i64]) -> (usize, usize, usize) {
    let lines = powers.iter().filter(|&&power| power > 0).count();
    let dots: i64 = powers
        .iter()
        .filter(|&&power| power > 0)
        .map(|&power| power - 1)
        .sum();
    let rank: i64 = powers
        .iter()
        .filter(|&&power| power < 0)
        .map(|&power| -power)
        .sum();
    (lines, dots as usize, rank as usize)
}

/// The supports of `supports` that no other contains (each once).
fn maximal(supports: &BTreeSet<u64>) -> Vec<u64> {
    supports
        .iter()
        .copied()
        .filter(|&support| {
            !supports
                .iter()
                .any(|&other| other != support && support & !other == 0)
        })
        .collect()
}

impl PLibrary {
    /// The facts of a routing decision for `keys` of `presentation`
    /// ([`PSweepRouteFacts`]): read only and cheap (the census and the owner
    /// graph; no payload is read, no table walked). RustRed's sweep estimate
    /// is computed only with `include_estimate` (it takes 0.1 to 20 s on
    /// five-loop key sets), and only when the sweep takes the keys.
    ///
    /// An unknown presentation or a key of another arity is an error; a
    /// presentation the sweep does not take is not (`sweep_supported` false).
    pub fn sweep_route_facts(
        &self,
        presentation: PresentationId,
        keys: &[IntegralKey],
        include_estimate: bool,
    ) -> Result<PSweepRouteFacts, PError> {
        let shown = self.sweep_presentation(presentation)?.clone();
        let distinct = self.route_keys(presentation, keys)?;
        let (mut max_lines, mut max_dots, mut max_rank) = (0, 0, 0);
        for key in &distinct {
            let (lines, dots, rank) = key_measures(key.powers());
            max_lines = max_lines.max(lines);
            max_dots = max_dots.max(dots);
            max_rank = max_rank.max(rank);
        }
        let eps_units = shown
            .lines()
            .map(|(_, line)| usize::from(line.eps_units))
            .sum();
        let supported = if distinct.is_empty() {
            self.sweep_supports(presentation)
        } else {
            self.sweep_supports_keys(presentation, &distinct)
        };
        let unsupported = match supported {
            Ok(()) => None,
            Err(PError::Sweep(failure)) if failure.kind == PSweepFailureKind::Unsupported => {
                Some(failure.message)
            }
            Err(error) => return Err(error),
        };
        let mut table_bytes = 0_u64;
        let (mut tables, mut unsized_tables) = (0, 0);
        for class in self.reached_classes(presentation, &distinct)? {
            let Some(payload) = self
                .owner(class)
                .and_then(|owner| owner.spec.payload.as_ref())
            else {
                continue;
            };
            tables += 1;
            match payload.len_hint() {
                Some(bytes) => table_bytes += bytes,
                None => unsized_tables += 1,
            }
        }
        let (mut estimate, mut estimate_refusal) = (None, None);
        if include_estimate && unsupported.is_none() && !distinct.is_empty() {
            let one = self.coefficient_context().one();
            let rhs = vec![
                distinct
                    .iter()
                    .map(|key| (key.clone(), one.clone()))
                    .collect::<Vec<_>>(),
            ];
            let request = PSweepRequest {
                presentation,
                rhs: &rhs,
                options: PSweepOptions::default(),
            };
            match self.sweep_estimate(&request) {
                Ok(value) => estimate = Some(value),
                Err(PError::Sweep(failure)) => estimate_refusal = Some(failure.to_string()),
                Err(error) => return Err(error),
            }
        }
        Ok(PSweepRouteFacts {
            presentation,
            family_name: shown.family.name().to_owned(),
            loops: usize::from(shown.loops),
            eps_units,
            sweep_supported: unsupported.is_none(),
            unsupported,
            keys: distinct.len(),
            max_lines,
            max_dots,
            max_rank,
            table_bytes,
            tables,
            unsized_tables,
            estimate,
            estimate_refusal,
        })
    }

    /// The owner classes that `keys` of `presentation` reach in the owner
    /// graph (see the module docs), sorted: the owners of the sectors of
    /// `presentation` at or below a key's sector, closed under the edge maps'
    /// child presentations and all their sectors' owners. With a key in the
    /// top sector it is the audit's `reach(P)`. [`PSweepRouteFacts::table_bytes`]
    /// sums the payloads of these classes.
    pub fn sweep_route_classes(
        &self,
        presentation: PresentationId,
        keys: &[IntegralKey],
    ) -> Result<BTreeSet<OwnerClassId>, PError> {
        self.sweep_presentation(presentation)?;
        let distinct = self.route_keys(presentation, keys)?;
        self.reached_classes(presentation, &distinct)
    }

    /// The distinct keys, in their first order; a key of another arity is an
    /// error.
    fn route_keys(
        &self,
        presentation: PresentationId,
        keys: &[IntegralKey],
    ) -> Result<Vec<IntegralKey>, PError> {
        let arity = self.sweep_presentation(presentation)?.slots.len();
        let mut seen = HashSet::with_capacity(keys.len());
        let mut distinct = Vec::new();
        for key in keys {
            if key.powers().len() != arity {
                return Err(PError::Unsupported(format!(
                    "a key with {} powers on presentation {} with {arity} slots",
                    key.powers().len(),
                    presentation.0
                )));
            }
            if seen.insert(key) {
                distinct.push(key.clone());
            }
        }
        Ok(distinct)
    }

    /// [`Self::sweep_route_classes`] of distinct keys of a known presentation.
    fn reached_classes(
        &self,
        presentation: PresentationId,
        keys: &[IntegralKey],
    ) -> Result<BTreeSet<OwnerClassId>, PError> {
        let forced = self.sweep_presentation(presentation)?.forced_axes();
        let supports: BTreeSet<u64> = keys
            .iter()
            .map(|key| {
                key.powers()
                    .iter()
                    .enumerate()
                    .filter(|&(_, &power)| power > 0)
                    .fold(forced, |mask, (slot, _)| mask | 1 << slot)
            })
            .collect();
        let tops = maximal(&supports);
        let census = self.census_compact();
        let mut reached = BTreeSet::new();
        let mut pending: Vec<OwnerClassId> = Vec::new();
        for (support, index) in census.presentation_sectors(presentation) {
            let Some(index) = index else {
                continue;
            };
            if !tops.iter().any(|&top| support & !top == 0) {
                continue;
            }
            let (_, class, _) = census.owner(index).ok_or_else(|| {
                PError::MalformedLibrary(format!(
                    "owner fate {index} of presentation {} is not in the census",
                    presentation.0
                ))
            })?;
            if reached.insert(class) {
                pending.push(class);
            }
        }
        // A presentation reached through an edge map contributes the owners
        // of all its sectors, once; the start presentation too if an edge
        // map leads back to it.
        let mut presentations = HashSet::new();
        while let Some(class) = pending.pop() {
            let Some(owner) = self.owner(class) else {
                continue;
            };
            for &edge in &owner.spec.edge_maps {
                let Some(map) = self.edge_maps().get(edge) else {
                    continue;
                };
                if !presentations.insert(map.child) {
                    continue;
                }
                for &child in self.presentation_classes(map.child)? {
                    if reached.insert(child) {
                        pending.push(child);
                    }
                }
            }
        }
        Ok(reached)
    }

    /// The owner classes of all sectors of a presentation, distinct and
    /// sorted (kept after the first call).
    fn presentation_classes(
        &self,
        presentation: PresentationId,
    ) -> Result<&[OwnerClassId], PError> {
        let all = self
            .route_classes()
            .get_or_init(|| PRouteClasses::new(self.presentations().len()));
        let Some(slot) = all.0.get(presentation.0 as usize) else {
            return Ok(&[]);
        };
        if let Some(known) = slot.get() {
            return Ok(&**known);
        }
        let census = self.census_compact();
        let mut classes = BTreeSet::new();
        for (_, index) in census.presentation_sectors(presentation) {
            let Some(index) = index else {
                continue;
            };
            let (_, class, _) = census.owner(index).ok_or_else(|| {
                PError::MalformedLibrary(format!(
                    "owner fate {index} of presentation {} is not in the census",
                    presentation.0
                ))
            })?;
            classes.insert(class);
        }
        Ok(&**slot.get_or_init(|| classes.into_iter().collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_measures_count_lines_dots_and_rank() {
        assert_eq!(key_measures(&[1, 1, 1, 0, 0]), (3, 0, 0));
        assert_eq!(key_measures(&[2, 1, 3, -1, 0]), (3, 3, 1));
        assert_eq!(key_measures(&[1, 0, 1, -2, -3]), (2, 0, 5));
        assert_eq!(key_measures(&[0, -1, 0]), (0, 0, 1));
        assert_eq!(key_measures(&[]), (0, 0, 0));
    }

    #[test]
    fn maximal_supports_drop_the_contained_ones() {
        let supports: BTreeSet<u64> = [0b0011, 0b0111, 0b1000, 0b0001, 0b1100].into();
        assert_eq!(maximal(&supports), vec![0b0111, 0b1100]);
        let one: BTreeSet<u64> = [0b101].into();
        assert_eq!(maximal(&one), vec![0b101]);
        assert!(maximal(&BTreeSet::new()).is_empty());
    }
}
