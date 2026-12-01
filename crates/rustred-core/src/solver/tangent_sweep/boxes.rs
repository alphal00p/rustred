//! The box of integrals of one sector, and the rules that size it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::super::SolverError;

/// Version of [`BoxRules`].
pub const BOX_RULES_VERSION: u32 = 1;

/// Family slots at most (6 bits per power in a packed integral).
pub(crate) const MAX_SLOTS: usize = 21;
/// Dotted lines at most.
pub(crate) const MAX_DOTTED: usize = 4;
/// Powers and numerator degrees at most (the packed powers are in
/// `[-32, 31]`).
pub(crate) const MAX_POWER: usize = 28;

/// Powers of one integral, as many as the family has denominators.
pub(crate) type Powers = [i8; MAX_SLOTS];

/// Packed powers, 6 bits per slot.
pub(crate) fn pack(powers: &Powers) -> u128 {
    powers.iter().enumerate().fold(0, |key, (slot, &power)| {
        key | (((power as i32 + 32) as u128) & 63) << (6 * slot)
    })
}

pub(crate) fn unpack(key: u128) -> Powers {
    std::array::from_fn(|slot| (((key >> (6 * slot)) & 63) as i32 - 32) as i8)
}

/// How far the box of a sector reaches beyond the demand, by the number of
/// lines of the sector.
///
/// The degree of the numerators is raised by `rank_margin`, the power of a
/// dotted line by `dot_margin`. The margins are data, not code: they come from
/// the closure runs, where a leftover at the edge of the box showed that a
/// margin was missing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxRules {
    pub version: u32,
    rank_margin: BTreeMap<usize, usize>,
    dot_margin: BTreeMap<usize, usize>,
    /// Margin of a number of lines without an entry.
    default_rank_margin: usize,
}

impl BoxRules {
    /// The rules of the closure runs of the five-loop propagator topologies:
    /// rank margin 2 at 13 and 14 lines, 1 at 11 and 12 lines, none below (the
    /// received rank of a pushed term falls by the number of pinched lines), no
    /// dot margin. A sector whose box is open with this margin is enlarged by
    /// one more degree ([`super::sweep`] detects it), which happens for a few
    /// sectors of at most ten lines.
    pub fn measured() -> Self {
        Self {
            version: BOX_RULES_VERSION,
            rank_margin: [
                (4, 0),
                (5, 0),
                (6, 0),
                (7, 0),
                (8, 0),
                (9, 0),
                (10, 0),
                (13, 2),
                (14, 2),
            ]
            .into(),
            dot_margin: BTreeMap::new(),
            default_rank_margin: 1,
        }
    }

    /// Set the margin of one number of lines.
    pub fn with_rank_margin(mut self, lines: usize, margin: usize) -> Self {
        self.rank_margin.insert(lines, margin);
        self
    }

    /// Set the dot margin of one number of lines.
    pub fn with_dot_margin(mut self, lines: usize, margin: usize) -> Self {
        self.dot_margin.insert(lines, margin);
        self
    }

    pub fn rank_margin(&self, lines: usize) -> usize {
        self.rank_margin
            .get(&lines)
            .copied()
            .unwrap_or(self.default_rank_margin)
    }

    pub fn dot_margin(&self, lines: usize) -> usize {
        self.dot_margin.get(&lines).copied().unwrap_or(0)
    }
}

/// The box of one sector: its lines, the powers of its dotted lines and the
/// numerator degree.
///
/// Every integral of the box has the lines of the sector at positive power
/// and every other slot at a nonpositive power. A dotted line has any power
/// up to its maximum (all combinations, optionally bounded by the total
/// number of dots); the other lines have power one; the numerators have any
/// total degree up to `rank`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectorBox {
    slots: usize,
    lines: Vec<usize>,
    numerators: Vec<usize>,
    dotted: Vec<usize>,
    maxima: Vec<usize>,
    /// All dot states, by total number of dots, then lexicographic; powers of
    /// the dotted lines.
    states: Vec<[u8; MAX_DOTTED]>,
    rank: usize,
}

impl SectorBox {
    /// `dotted` pairs a line of the sector with its maximal power (power 1
    /// at least; a line of power 1 is not dotted). `max_dots` bounds the sum of
    /// `power - 1` over the dotted lines.
    pub fn new(
        slots: usize,
        lines: &[usize],
        dotted: &[(usize, usize)],
        rank: usize,
        max_dots: Option<usize>,
    ) -> Result<Self, SolverError> {
        let input = |message: String| SolverError::InvalidInput(message);
        if slots == 0 || slots > MAX_SLOTS {
            return Err(input(format!(
                "a box needs 1 to {MAX_SLOTS} slots, not {slots}"
            )));
        }
        if rank > MAX_POWER || lines.is_empty() {
            return Err(input(format!(
                "a box needs at least one line and a numerator degree of at most {MAX_POWER}"
            )));
        }
        let mut is_line = vec![false; slots];
        for &line in lines {
            if line >= slots || std::mem::replace(&mut is_line[line], true) {
                return Err(input(format!("line {line} is not a distinct slot")));
            }
        }
        let mut kept: Vec<(usize, usize)> = Vec::new();
        for &(line, power) in dotted {
            if !is_line.get(line).copied().unwrap_or(false) {
                return Err(input(format!(
                    "dotted line {line} is not a line of the sector"
                )));
            }
            if power > MAX_POWER || kept.iter().any(|&(other, _)| other == line) {
                return Err(input(format!(
                    "dotted line {line} is repeated or its power {power} exceeds {MAX_POWER}"
                )));
            }
            if power > 1 {
                kept.push((line, power));
            }
        }
        if kept.len() > MAX_DOTTED {
            let dotted: Vec<usize> = kept.iter().map(|&(line, _)| line).collect();
            return Err(input(format!(
                "more than {MAX_DOTTED} dotted lines ({dotted:?}) in the sector of the lines {lines:?}"
            )));
        }
        kept.sort_unstable();
        let mut lines = lines.to_vec();
        lines.sort_unstable();
        let mut states = Vec::new();
        let mut current = [1u8; MAX_DOTTED];
        fn fill(
            states: &mut Vec<[u8; MAX_DOTTED]>,
            current: &mut [u8; MAX_DOTTED],
            dotted: &[(usize, usize)],
            position: usize,
            max_dots: usize,
        ) {
            if position == dotted.len() {
                if current.iter().map(|&p| p as usize - 1).sum::<usize>() <= max_dots {
                    states.push(*current);
                }
                return;
            }
            for power in 1..=dotted[position].1 {
                current[position] = power as u8;
                fill(states, current, dotted, position + 1, max_dots);
            }
            current[position] = 1;
        }
        fill(
            &mut states,
            &mut current,
            &kept,
            0,
            max_dots.unwrap_or(usize::MAX),
        );
        states.sort_by_key(|state| (state.iter().map(|&p| u32::from(p)).sum::<u32>(), *state));
        Ok(Self {
            slots,
            numerators: (0..slots).filter(|slot| !is_line[*slot]).collect(),
            lines,
            dotted: kept.iter().map(|&(line, _)| line).collect(),
            maxima: kept.iter().map(|&(_, power)| power).collect(),
            states,
            rank,
        })
    }

    pub fn slots(&self) -> usize {
        self.slots
    }

    pub fn lines(&self) -> &[usize] {
        &self.lines
    }

    pub fn numerators(&self) -> &[usize] {
        &self.numerators
    }

    pub fn dotted(&self) -> &[usize] {
        &self.dotted
    }

    pub(crate) fn maxima(&self) -> &[usize] {
        &self.maxima
    }

    pub fn rank(&self) -> usize {
        self.rank
    }

    /// Number of dot states.
    pub fn state_count(&self) -> usize {
        self.states.len()
    }

    /// Powers of the dotted lines in one state.
    pub(crate) fn state(&self, index: usize) -> &[u8; MAX_DOTTED] {
        &self.states[index]
    }

    pub(crate) fn state_index(&self, powers: &[u8; MAX_DOTTED]) -> Option<usize> {
        self.states.iter().position(|state| state == powers)
    }

    /// Whether the box contains the integral, and where; see [`Place`].
    pub(crate) fn place(&self, powers: &Powers) -> Result<Place, OutsideBox> {
        if powers[self.slots..].iter().any(|&power| power != 0) {
            return Err(OutsideBox::Slots);
        }
        let mut degree = 0;
        for &slot in &self.numerators {
            if powers[slot] > 0 {
                return Err(OutsideBox::OtherSector);
            }
            degree += (-powers[slot]) as usize;
        }
        let mut state = [1u8; MAX_DOTTED];
        for &line in &self.lines {
            if powers[line] <= 0 {
                return Err(OutsideBox::OtherSector);
            }
            match self.dotted.iter().position(|&dotted| dotted == line) {
                Some(position) => state[position] = powers[line] as u8,
                None if powers[line] != 1 => return Err(OutsideBox::Dots),
                None => {}
            }
        }
        let state = self.state_index(&state).ok_or(OutsideBox::Dots)?;
        if degree > self.rank {
            return Err(OutsideBox::Rank);
        }
        Ok(Place { degree, state })
    }
}

/// Place of an integral in a [`SectorBox`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Place {
    pub(crate) degree: usize,
    pub(crate) state: usize,
}

/// Why an integral is not in a box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutsideBox {
    /// Of another sector.
    OtherSector,
    /// A dot beyond the maximal power, or on a line that is not dotted.
    Dots,
    /// Numerator degree beyond the box.
    Rank,
    /// A slot the family does not have.
    Slots,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn powers(values: &[i8]) -> Powers {
        let mut out = [0; MAX_SLOTS];
        out[..values.len()].copy_from_slice(values);
        out
    }

    #[test]
    fn integrals_are_packed_losslessly() {
        for values in [vec![1i8, -3, 0, 5], vec![-32, 31, 7, -1], vec![0; 21]] {
            let key = powers(&values);
            assert_eq!(unpack(pack(&key)), key);
        }
    }

    #[test]
    fn dot_states_are_ordered_by_total_dots() {
        let sector = SectorBox::new(6, &[0, 1, 2, 4], &[(2, 3), (4, 2)], 3, None).unwrap();
        let states: Vec<_> = (0..sector.state_count())
            .map(|index| (sector.state(index)[0], sector.state(index)[1]))
            .collect();
        assert_eq!(states, [(1, 1), (1, 2), (2, 1), (2, 2), (3, 1), (3, 2)]);
        // (3, 1) and (2, 2) have two dots each; the maximal total bounds them.
        let bounded = SectorBox::new(6, &[0, 1, 2, 4], &[(2, 3), (4, 2)], 3, Some(1)).unwrap();
        assert_eq!(bounded.state_count(), 3);
        assert_eq!(sector.numerators(), [3, 5]);
    }

    #[test]
    fn places_are_typed() {
        let sector = SectorBox::new(5, &[0, 1, 2], &[(1, 3)], 2, None).unwrap();
        let place = |values: &[i8]| sector.place(&powers(values));
        assert_eq!(place(&[1, 3, 1, -2, 0]).unwrap().degree, 2);
        assert_eq!(
            place(&[1, 3, 1, -2, 0]).unwrap().state,
            sector.state_index(&[3, 1, 1, 1]).unwrap()
        );
        assert_eq!(place(&[1, 4, 1, 0, 0]), Err(OutsideBox::Dots));
        assert_eq!(place(&[2, 1, 1, 0, 0]), Err(OutsideBox::Dots));
        assert_eq!(place(&[1, 1, 1, -2, -1]), Err(OutsideBox::Rank));
        assert_eq!(place(&[1, 0, 1, 0, 0]), Err(OutsideBox::OtherSector));
        assert_eq!(place(&[1, 1, 1, 1, 0]), Err(OutsideBox::OtherSector));
    }

    #[test]
    fn invalid_boxes_are_refused() {
        assert!(SectorBox::new(22, &[0], &[], 1, None).is_err());
        assert!(SectorBox::new(5, &[], &[], 1, None).is_err());
        assert!(SectorBox::new(5, &[0, 0], &[], 1, None).is_err());
        assert!(SectorBox::new(5, &[0], &[(1, 2)], 1, None).is_err());
        assert!(SectorBox::new(5, &[0, 1], &[(1, 2), (1, 3)], 1, None).is_err());
        assert!(SectorBox::new(5, &[0], &[], MAX_POWER + 1, None).is_err());
    }

    #[test]
    fn margins_follow_the_line_count() {
        let rules = BoxRules::measured().with_dot_margin(14, 1);
        assert_eq!(rules.rank_margin(14), 2);
        assert_eq!(rules.rank_margin(13), 2);
        assert_eq!(rules.rank_margin(12), 1);
        assert_eq!(rules.rank_margin(8), 0);
        assert_eq!(rules.dot_margin(14), 1);
        assert_eq!(rules.dot_margin(11), 0);
        assert_eq!(rules.with_rank_margin(12, 2).rank_margin(12), 2);
    }
}
