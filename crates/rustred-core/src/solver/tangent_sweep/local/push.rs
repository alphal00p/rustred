//! The pinched terms of the relations that a reduction used, as flat arrays of
//! the sectors below.
//!
//! Many relations of one seed are used together, and their fields share the
//! effects of their pinching terms ([`Pinch`]). So the relations are grouped by
//! seed: first the coefficients of one effect are added up over the fields,
//! then every effect is placed once, in the array of the child that it leads
//! to. Effects that lead to sectors that vanish have no target.

use std::collections::HashMap;
use std::sync::Arc;

use super::super::super::SolverError;
use super::super::boxes::{MAX_DOTTED, MAX_POWER, MAX_SLOTS, SectorBox};
use super::super::flat::{Layout, SweepShape};
use super::super::point::{Deferred, Fe};
use super::super::rows::{IsZero, Pinch};
use super::{LearnedSector, Used};

/// No child.
pub(super) const NONE: u32 = u32::MAX;

/// Where an effect leads from one dot state.
#[derive(Clone, Copy)]
pub(super) struct Target {
    /// Position among the children, or [`NONE`].
    pub(super) child: u32,
    /// First step and number of steps.
    pub(super) first: u32,
    pub(super) steps: u32,
    /// Dot state in the child.
    pub(super) state: u32,
    /// Numerator degree of the child's integral minus that of the seed.
    pub(super) degree: i32,
}

/// A summand of the position of a monomial: a table entry at `offset` plus the
/// degree of the last numerators of the seed, from number `suffix` on.
#[derive(Clone, Copy)]
pub(super) struct Step {
    pub(super) offset: i32,
    pub(super) suffix: u32,
}

/// The children of a sector and the targets of every effect.
pub(in super::super) struct PushPlan {
    pub(super) children: Vec<Arc<Layout>>,
    /// `[state][effect]`.
    pub(super) targets: Vec<Vec<Target>>,
    pub(super) steps: Vec<Step>,
    /// Table of [`Layout`] positions, one row per number of variables.
    pub(super) table: Vec<u32>,
}

/// Arrays of the children: the child, its flat array.
pub(in super::super) type Children = Vec<(Arc<Layout>, Vec<Fe>)>;

/// Length of a row of the table.
const WIDTH: usize = MAX_POWER + 2;

impl PushPlan {
    /// With `zero`, effects that lead to vanishing sectors are dropped.
    pub(in super::super) fn new(
        bx: &SectorBox,
        pinches: &[Pinch],
        cut_dotted: [bool; MAX_DOTTED],
        shape: &SweepShape,
        zero: Option<IsZero<'_>>,
    ) -> Result<Self, SolverError> {
        let own = bx.lines().iter().fold(0u64, |mask, &line| mask | 1 << line);
        let dotted: Vec<(usize, usize)> = bx
            .dotted()
            .iter()
            .copied()
            .zip(bx.maxima().iter().copied())
            .collect();
        let mut children: Vec<Arc<Layout>> = Vec::new();
        let mut index: HashMap<u64, u32> = HashMap::new();
        let mut steps: Vec<Step> = Vec::new();
        let mut known: HashMap<(u32, [i8; MAX_SLOTS]), u32> = HashMap::new();
        let mut targets = Vec::with_capacity(bx.state_count());
        for state in 0..bx.state_count() {
            let powers = bx.state(state);
            let mut list = Vec::with_capacity(pinches.len());
            for pinch in pinches {
                let mut mask = own & !pinch.pinched;
                let mut dead = false;
                for (position, &line) in bx.dotted().iter().enumerate() {
                    if pinch.dots[position] >= powers[position] {
                        mask &= !(1 << line);
                        dead |= cut_dotted[position];
                    }
                }
                let none = Target {
                    child: NONE,
                    first: 0,
                    steps: 0,
                    state: 0,
                    degree: 0,
                };
                if mask == own || dead {
                    list.push(none);
                    continue;
                }
                let child = match index.get(&mask) {
                    Some(&child) => child,
                    None => {
                        let vanishes = match zero {
                            Some(zero) => zero(mask)?,
                            None => false,
                        };
                        let child = if vanishes {
                            NONE
                        } else {
                            children.push(shape.layout(mask, &dotted)?);
                            (children.len() - 1) as u32
                        };
                        index.insert(mask, child);
                        child
                    }
                };
                if child == NONE {
                    list.push(none);
                    continue;
                }
                let layout = &children[child as usize];
                // Exponents of the child's numerators apart from the seed's.
                let mut constant = [0i8; MAX_SLOTS];
                let mut degree = 0i32;
                for (entry, &slot) in constant.iter_mut().zip(&layout.numerators) {
                    *entry = if own >> slot & 1 == 1 {
                        // A pinched line: its exponent minus its power.
                        let power = bx
                            .dotted()
                            .iter()
                            .position(|&line| line == slot)
                            .map_or(1, |position| powers[position] as i8);
                        pinch.shift[slot] - power
                    } else {
                        pinch.shift[slot]
                    };
                    degree += i32::from(*entry);
                }
                let mut dots = [1u8; MAX_DOTTED];
                for (entry, &line) in dots.iter_mut().zip(&layout.dotted) {
                    if let Some(position) = bx.dotted().iter().position(|&own| own == line) {
                        *entry = powers[position] - pinch.dots[position];
                    }
                }
                let target_state = layout.state(&dots).ok_or_else(|| {
                    super::internal("a pushed integral has a power beyond the sweep's")
                })?;
                let count = layout.numerators.len();
                let first = match known.get(&(child, constant)) {
                    Some(&first) => first,
                    None => {
                        let first = steps.len() as u32;
                        // Position v: the degree of the numerators after it.
                        for position in 0..count.saturating_sub(1) {
                            let slot = layout.numerators[position];
                            let suffix =
                                bx.numerators().partition_point(|&other| other <= slot) as u32;
                            let after: i32 = constant[position + 1..count]
                                .iter()
                                .map(|&value| i32::from(value))
                                .sum();
                            let row = count - 1 - position;
                            steps.push(Step {
                                offset: (row * WIDTH) as i32 + after,
                                suffix,
                            });
                        }
                        known.insert((child, constant), first);
                        first
                    }
                };
                list.push(Target {
                    child,
                    first,
                    steps: count.saturating_sub(1) as u32,
                    state: target_state as u32,
                    degree,
                });
            }
            targets.push(list);
        }
        let mut table = vec![0u32; (MAX_SLOTS + 1) * WIDTH];
        for variables in 0..=MAX_SLOTS {
            for degree in 0..WIDTH {
                table[variables * WIDTH + degree] = shape.below(variables, degree);
            }
        }
        Ok(Self {
            children,
            targets,
            steps,
            table,
        })
    }
}

impl LearnedSector {
    /// `- weight * relation` summed over the used relations, the terms with a
    /// pinched line only: the arrays of the children that got a nonzero entry,
    /// and the number of terms.
    pub(super) fn push(
        &self,
        used: &[Used],
        plan: &PushPlan,
    ) -> Result<(Children, usize), SolverError> {
        let arith = &self.arith;
        let mut order: Vec<u32> = (0..used.len() as u32).collect();
        order.sort_by_key(|&index| {
            let seed = used[index as usize].seed;
            (seed.state, seed.degree, seed.monomial)
        });
        if plan.targets.len() != self.bx.state_count()
            || plan
                .targets
                .iter()
                .any(|list| list.len() != self.rows.pinches.len())
        {
            return Err(super::internal("the push plan is of another box"));
        }
        let mut sums = vec![Deferred::default(); self.rows.pinches.len()];
        let mut arrays: Vec<Vec<Fe>> = vec![Vec::new(); plan.children.len()];
        let mut suffixes = [0usize; MAX_SLOTS + 1];
        let mut terms = 0usize;
        for group in order.chunk_by(|&a, &b| used[a as usize].seed == used[b as usize].seed) {
            let seed = used[group[0] as usize].seed;
            let monomial = self.monomial(seed);
            let powers = self.bx.state(seed.state);
            for &index in group {
                let entry = &used[index as usize];
                let row = &self.rows.fields[entry.field as usize];
                let weight = arith.neg(entry.weight);
                let mut part = |list: &[(u32, Fe)], factor: Fe| {
                    terms += list.len();
                    for &(pinch, value) in list {
                        arith.defer(&mut sums[pinch as usize], factor, value);
                    }
                };
                part(&row.pinch_constant, weight);
                for (list, &power) in row.fixed.pinch_powers.iter().zip(powers) {
                    part(list, arith.mul(weight, self.small[power as usize]));
                }
                for (list, &exponent) in row.fixed.pinch_numerators.iter().zip(monomial) {
                    if exponent != 0 {
                        part(list, arith.mul(weight, self.small[exponent as usize]));
                    }
                }
            }
            // Degrees of the seed's last numerators.
            let count = self.columns.numerators;
            suffixes[count] = 0;
            for position in (0..count).rev() {
                suffixes[position] = suffixes[position + 1] + monomial[position] as usize;
            }
            for (sum, target) in sums.iter_mut().zip(&plan.targets[seed.state]) {
                if *sum == 0 {
                    continue;
                }
                let value = arith.settle(std::mem::take(sum));
                if target.child == NONE || arith.is_zero(value) {
                    continue;
                }
                let layout = &plan.children[target.child as usize];
                let degree = usize::try_from(seed.degree as i32 + target.degree)
                    .ok()
                    .filter(|&degree| degree <= MAX_POWER)
                    .ok_or_else(|| super::internal("a pushed integral has a bad degree"))?;
                let mut position = layout.piece(degree, target.state as usize).start;
                let first = target.first as usize;
                for step in &plan.steps[first..first + target.steps as usize] {
                    let entry = step.offset + suffixes[step.suffix as usize] as i32;
                    position += plan.table[entry as usize] as usize;
                }
                let array = &mut arrays[target.child as usize];
                if position >= array.len() {
                    array.resize(layout.length(degree), arith.zero());
                }
                let entry = &mut array[position];
                *entry = arith.add(*entry, value);
            }
        }
        let children = plan
            .children
            .iter()
            .zip(arrays)
            .filter(|(_, array)| !array.is_empty())
            .map(|(layout, array)| (layout.clone(), array))
            .collect();
        Ok((children, terms))
    }
}
