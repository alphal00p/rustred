//! The interface every lane implements (owner: M2-I0 rr-iface).
use crate::algebra::Coefficient;
use crate::reduction::ReductionLimits;
use crate::sector::ComplexityKey;

use super::error::PError;
use super::lane::{LaneRoles, OwnerLane};
use super::library::{PLibrary, POwner, POwnerSpec};
use super::tag::GammaTag;
use super::{PTerminalId, PresentationId};

/// One lane program. Pure: the same key gives the same output, so a step can
/// be recorded and replayed.
pub trait PLaneStep: Send + Sync {
    fn lane(&self) -> OwnerLane;
    fn step(&self, cx: &PStepContext<'_>, key: &PKeyView<'_>) -> Result<PStepOut, PError>;
    /// The order of this owner's keys, a pure function of `powers`: a same-owner
    /// Apply child must lie strictly below its parent, or the Ordered engine
    /// refuses the step. The default fits every lane without same-owner
    /// children and the Triangle lane; a Custom owner returns the order its
    /// rules were generated in.
    fn order_key(&self, cx: &PStepContext<'_>, powers: &[i64]) -> Result<POrderKey, PError> {
        default_order_key(&cx.owner.spec, powers)
    }
    /// memlow1: drop a lazily built program that no step holds (it is built
    /// again on its next use); returns the bytes its budget counted. Every
    /// other lane keeps its program (0).
    fn release_program(&self) -> u64 {
        0
    }
    /// boxed-node: `Some(inside)` for an owner whose table covers only a box
    /// of its keys (a boxed Custom owner), `None` for every other owner. The
    /// load-time descent check steps only witness keys inside the box.
    fn box_contains(&self, _powers: &[i64]) -> Option<bool> {
        None
    }

    /// t162-export: the node named by the box record of a boxed Custom owner
    /// (`None` for every other owner).
    fn boxed_node(&self) -> Option<&str> {
        None
    }

    /// vk5l WP1: the box record of a boxed Custom owner (`None` for every
    /// other owner); forwarded by an evictable (lazy) program, unlike
    /// [`Self::boxed_node`].
    fn boxed_record(&self) -> Option<std::sync::Arc<super::table_import::BoxedNodeRecord>> {
        None
    }

    /// vk5l WP2: [`Self::boxed_record`] when it is known WITHOUT building
    /// the program (a lazy program answers from its memory of an earlier
    /// build, else `None`); every resident program answers as
    /// [`Self::boxed_record`].
    fn boxed_record_if_known(
        &self,
    ) -> Option<std::sync::Arc<super::table_import::BoxedNodeRecord>> {
        self.boxed_record()
    }

    /// vk5l WP2: the size of a boxed owner's certified key set.
    fn certified_keys(&self) -> Option<u64> {
        None
    }

    /// Orbit canonicalisation of a boxed owner (T162 / T178 / T266): whether
    /// `powers` is in its domain (its certified key set, else its box);
    /// `None` for an owner that is not boxed. A boxed owner's key is only
    /// moved onto an image in its domain.
    fn certified_contains(&self, _powers: &[i64]) -> Option<bool> {
        None
    }

    /// vk5l WP2: one rule chain of a boxed Custom owner from `from` to `to`
    /// (owner keys) through its rules and the recipe relations solved so far,
    /// at most `budget` keys expanded (`None`: not found, or no such owner).
    fn recipe_chain(
        &self,
        _from: &[i64],
        _to: &[i64],
        _budget: usize,
    ) -> Option<Vec<super::recipes::PChainLink>> {
        None
    }
}

/// The entries of [`POrderKey::Lexicographic`].
pub type OrderEntries = smallvec::SmallVec<[i64; 4]>;

/// Position of a key among the keys of one owner, larger first.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum POrderKey {
    /// Compared entry by entry (rr-alloc: inline up to 4 entries, no heap
    /// allocation per priority; the order is that of the entries).
    Lexicographic(OrderEntries),
    /// The order of a generated rule set.
    Complexity(ComplexityKey),
}

/// [`PLaneStep::order_key`] of a lane without an order of its own: on a Triangle
/// owner `n_b + n_c1 + n_c2`, which every step lowers, then the distance
/// `Sum_{n > 0} (n - 1) + Sum_{n <= 0} |n|` from the corner of the sector.
pub fn default_order_key(owner: &POwnerSpec, powers: &[i64]) -> Result<POrderKey, PError> {
    let mut key = OrderEntries::new();
    if let LaneRoles::Triangle(roles) = owner.roles {
        let mut lowered = 0_i64;
        for slot in [roles.b, roles.c[0], roles.c[1]] {
            let power = powers.get(usize::from(slot)).ok_or_else(|| {
                PError::Contract(format!(
                    "triangle slot {slot} on a key of {} slots",
                    powers.len()
                ))
            })?;
            lowered = lowered.saturating_add(*power);
        }
        key.push(lowered);
    }
    key.push(powers.iter().fold(0_i64, |distance, &power| {
        distance.saturating_add(if power > 0 {
            power - 1
        } else {
            power.saturating_neg()
        })
    }));
    Ok(POrderKey::Lexicographic(key))
}

pub struct PStepContext<'a> {
    pub library: &'a PLibrary,
    pub owner: &'a POwner,
    pub limits: &'a ReductionLimits,
}

/// The key of one step: the powers of the presentation (its arity) and the
/// absolute tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PKeyView<'a> {
    pub presentation: PresentationId,
    pub powers: &'a [i64],
    pub tag: &'a GammaTag,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PStage {
    Route,
    Apply,
}

/// One child key with its absolute tag (parent tag + relative tag of the step)
/// and its weight in `Q(d)`, context `{d}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PChild {
    pub stage: PStage,
    pub presentation: PresentationId,
    pub powers: Vec<i64>,
    pub tag: GammaTag,
    pub coefficient: Coefficient,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PStepOut {
    pub children: Vec<PChild>,
    /// A terminal, its absolute tag and its weight, as for a [`PChild`].
    pub terminals: Vec<(PTerminalId, GammaTag, Coefficient)>,
    pub conditions: Vec<Coefficient>,
}
