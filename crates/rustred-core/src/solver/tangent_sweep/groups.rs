//! Sums with many dotted lines, in groups.
//!
//! The box of a sector holds all combinations of the powers of its dotted lines,
//! and a box has few of those. A sum whose integrals have dots on many different
//! lines is therefore swept in groups of integrals with the same few dotted lines;
//! the terminals of the groups are added.

use std::collections::{BTreeMap, BTreeSet};

use super::super::SolverError;
use super::boxes::MAX_DOTTED;
use super::sweep::{Demand, SweepResult};

/// Dotted lines of a group, unless one integral has more.
const GROUP_LINES: usize = 2;

/// The lines of one group, with the largest powers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DotGroup {
    pub(super) dots: Vec<(usize, usize)>,
}

impl DotGroup {
    /// The dotted lines of all integrals, with the largest powers.
    pub(super) fn of(integrals: &[Vec<i16>]) -> Self {
        let mut largest: BTreeMap<usize, usize> = BTreeMap::new();
        for integral in integrals {
            for line in dotted(integral) {
                let entry = largest.entry(line).or_insert(1);
                *entry = (*entry).max(integral[line] as usize);
            }
        }
        Self {
            dots: largest.into_iter().collect(),
        }
    }

    /// Whether an integral has no larger powers than the group.
    pub(super) fn covers(&self, integral: &[i16]) -> bool {
        dotted(integral).iter().all(|line| {
            let power = integral[*line] as usize;
            self.dots
                .iter()
                .any(|&(own, most)| own == *line && power <= most)
        })
    }

    /// Whether the dotted lines of an integral are lines of the group.
    pub(super) fn holds(&self, integral: &[i16]) -> bool {
        dotted(integral)
            .iter()
            .all(|line| self.dots.iter().any(|(own, _)| own == line))
    }
}

/// The lines with a power above one.
fn dotted(integral: &[i16]) -> Vec<usize> {
    (0..integral.len())
        .filter(|&slot| integral[slot] > 1)
        .collect()
}

/// Groups that hold all integrals: every integral belongs to the first group
/// that holds its dotted lines. There is at least one group.
pub(super) fn dot_groups<'a>(
    integrals: impl IntoIterator<Item = &'a [i16]>,
) -> Result<Vec<DotGroup>, SolverError> {
    let mut sets: BTreeSet<Vec<usize>> = BTreeSet::new();
    let mut largest: BTreeMap<usize, usize> = BTreeMap::new();
    for integral in integrals {
        let set = dotted(integral);
        if set.len() > MAX_DOTTED {
            return Err(SolverError::InvalidInput(format!(
                "the integral {integral:?} has more than {MAX_DOTTED} dotted lines"
            )));
        }
        for &line in &set {
            let entry = largest.entry(line).or_insert(1);
            *entry = (*entry).max(integral[line] as usize);
        }
        sets.insert(set);
    }
    let mut sets: Vec<Vec<usize>> = sets.into_iter().collect();
    // The largest sets first.
    sets.sort_by_key(|set| (std::cmp::Reverse(set.len()), set.clone()));
    let mut groups: Vec<BTreeSet<usize>> = Vec::new();
    for set in sets {
        let fits = groups.iter_mut().find(|group| {
            let more = set.iter().filter(|line| !group.contains(line)).count();
            more == 0 || group.len() + more <= GROUP_LINES
        });
        match fits {
            Some(group) => group.extend(set),
            None => groups.push(set.into_iter().collect()),
        }
    }
    if groups.is_empty() {
        groups.push(BTreeSet::new());
    }
    Ok(groups
        .into_iter()
        .map(|group| DotGroup {
            dots: group
                .into_iter()
                .map(|line| (line, largest[&line]))
                .collect(),
        })
        .collect())
}

/// The parts of demands (per right-hand side) that belong to the groups.
pub(super) fn split(groups: &[DotGroup], demands: &[Demand]) -> Vec<Vec<Demand>> {
    let mut parts = vec![vec![Demand::new(); demands.len()]; groups.len()];
    for (index, demand) in demands.iter().enumerate() {
        for (integral, coefficient) in demand {
            if let Some(group) = groups.iter().position(|group| group.holds(integral)) {
                parts[group][index].push((integral.clone(), *coefficient));
            }
        }
    }
    parts
}

/// The sum of the results of the groups at one point.
pub(super) fn add_results(
    prime: u64,
    parts: Vec<Result<SweepResult, SolverError>>,
) -> Result<SweepResult, SolverError> {
    let mut parts = parts.into_iter();
    let mut total = parts
        .next()
        .unwrap_or_else(|| Err(SolverError::Certification("internal: no group".into())))?;
    for part in parts {
        let part = part?;
        for (sum, own) in total.terminals.iter_mut().zip(&part.terminals) {
            for (terminal, &value) in own {
                let entry = sum.entry(terminal.clone()).or_insert(0);
                *entry = ((u128::from(*entry) + u128::from(value)) % u128::from(prime)) as u64;
            }
            sum.retain(|_, value| *value != 0);
        }
        total.join_report(part);
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_hold_every_integral() {
        let integrals: Vec<Vec<i16>> = vec![
            vec![1, 1, 1, 1, 1, 1, 0],
            vec![2, 1, 1, 1, 1, 1, 0],
            vec![1, 3, 1, 1, 1, 1, -1],
            vec![2, 1, 2, 1, 1, 1, 0],
            vec![1, 1, 1, 2, 2, 2, 0],
            vec![1, 1, 1, 1, 1, 2, 0],
            vec![1, 1, 1, 1, 2, 1, 0],
        ];
        let groups = dot_groups(integrals.iter().map(Vec::as_slice)).unwrap();
        assert_eq!(
            groups,
            [
                vec![(3, 2), (4, 2), (5, 2)],
                vec![(0, 2), (2, 2)],
                vec![(1, 3)]
            ]
            .map(|dots| DotGroup { dots })
        );
        let demand: Demand = integrals.iter().map(|i| (i.clone(), 1)).collect();
        let parts = split(&groups, &[demand.clone(), Demand::new()]);
        assert_eq!(
            parts.iter().map(|part| part[0].len()).sum::<usize>(),
            integrals.len()
        );
        assert_eq!(parts[0][0].len(), 4);
        assert!(parts.iter().all(|part| part[1].is_empty()));
        assert_eq!(dot_groups([]).unwrap().len(), 1);
        let many = vec![2i16; 5];
        let refused = dot_groups([many.as_slice()]).unwrap_err().to_string();
        assert!(refused.contains("[2, 2, 2, 2, 2]"), "{refused}");
    }
}
