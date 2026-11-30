//! Flat arrays of the integrals of one sector, for the demands that the
//! sectors hand down.
//!
//! The relations never raise a denominator power, so the powers of the lines
//! are bounded by the largest powers of the demand and the margins of the boxes
//! above ([`SweepShape`]), and the integrals of a sector are a box: by numerator degree, then dot state, then
//! the numerator monomial. A degree more is an appended piece, so the arrays
//! grow with the degree that arrives.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use super::super::SolverError;
use super::boxes::{MAX_DOTTED, MAX_POWER, MAX_SLOTS, Powers, SectorBox, pack};
use super::local::WeightedIntegral;
use super::point::{Arith, Fe};

/// Largest powers of the slots over all integrals of a sweep, and the layouts
/// of its sectors.
pub(crate) struct SweepShape {
    slots: usize,
    largest: Vec<i16>,
    /// By the number of lines of a sector: how much the boxes of the sectors
    /// above raise the powers.
    margins: Vec<i16>,
    /// `[k][t]`: monomials of `k` variables of a degree below `t`, which is
    /// the number of monomials of `k + 1` variables of degree `t - 1`.
    below: Vec<Vec<u32>>,
    layouts: RwLock<HashMap<u64, Arc<Layout>>>,
}

impl SweepShape {
    /// `largest[slot]`: the largest power, at least one for a line;
    /// `margins[lines]`: how much larger a power above one may be in a sector
    /// with this number of lines.
    pub(crate) fn new(slots: usize, largest: &[i16], margins: &[i16]) -> Result<Self, SolverError> {
        if largest.len() != slots || slots > MAX_SLOTS {
            return Err(SolverError::InvalidInput(format!(
                "{} largest powers for {slots} slots",
                largest.len()
            )));
        }
        let raise = margins.iter().copied().max().unwrap_or(0);
        if let Some(power) = largest
            .iter()
            .find(|&&power| power > 1 && power + raise > MAX_POWER as i16)
        {
            return Err(SolverError::InvalidInput(format!(
                "the power {power} is out of range"
            )));
        }
        let mut below = vec![vec![0u32; MAX_POWER + 2]; MAX_SLOTS + 1];
        // below[k][t] = below[k][t - 1] + (monomials of k variables of degree t - 1)
        for (variables, row) in below.iter_mut().enumerate().skip(1) {
            for (t, entry) in row.iter_mut().enumerate().skip(1) {
                *entry = binomial(t - 1 + variables, variables);
            }
        }
        Ok(Self {
            slots,
            largest: largest.to_vec(),
            margins: margins.to_vec(),
            below,
            layouts: RwLock::new(HashMap::new()),
        })
    }

    /// The largest powers and the margins.
    pub(crate) fn bounds(&self) -> (Vec<i16>, Vec<i16>) {
        (self.largest.clone(), self.margins.clone())
    }

    /// The layout of a sector.
    pub(crate) fn layout(&self, mask: u64) -> Result<Arc<Layout>, SolverError> {
        if let Some(layout) = self.layouts.read().expect("layouts").get(&mask) {
            return Ok(layout.clone());
        }
        let layout = Arc::new(Layout::new(self, mask)?);
        self.layouts
            .write()
            .expect("layouts")
            .insert(mask, layout.clone());
        Ok(layout)
    }

    /// Monomials of `variables` variables of a degree below `degree`.
    pub(crate) fn below(&self, variables: usize, degree: usize) -> u32 {
        self.below[variables][degree]
    }

    /// Number of monomials of `variables` variables and degree `degree`.
    fn monomials(&self, variables: usize, degree: usize) -> usize {
        match variables {
            0 => usize::from(degree == 0),
            1 => 1,
            _ => self.below[variables - 1][degree + 1] as usize,
        }
    }
}

fn binomial(n: usize, k: usize) -> u32 {
    let value = (0..k).fold(1u128, |value, i| value * (n - i) as u128 / (i + 1) as u128);
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// The order of the integrals of one sector in its flat array.
pub(crate) struct Layout {
    pub(crate) mask: u64,
    /// Slots with a nonpositive power, in order.
    pub(crate) numerators: Vec<usize>,
    /// Lines whose power may exceed one, and their largest powers.
    pub(crate) dotted: Vec<usize>,
    pub(crate) states: Vec<[u8; MAX_DOTTED]>,
    /// Monomials per degree.
    number: Vec<usize>,
    /// First position of a degree.
    first: Vec<usize>,
}

impl Layout {
    fn new(shape: &SweepShape, mask: u64) -> Result<Self, SolverError> {
        let lines: Vec<usize> = (0..shape.slots).filter(|s| mask >> s & 1 == 1).collect();
        let margin = shape.margins.get(lines.len()).copied().unwrap_or(0);
        let dotted: Vec<(usize, usize)> = lines
            .iter()
            .filter(|&&line| shape.largest[line] > 1)
            .map(|&line| (line, (shape.largest[line] + margin) as usize))
            .collect();
        // The states of the box of the sector, in the box's order.
        let bx = SectorBox::new(shape.slots, &lines, &dotted, 0, None)?;
        let states: Vec<[u8; MAX_DOTTED]> = (0..bx.state_count())
            .map(|state| *bx.state(state))
            .collect();
        let numerators = bx.numerators().to_vec();
        let number: Vec<usize> = (0..=MAX_POWER)
            .map(|degree| shape.monomials(numerators.len(), degree))
            .collect();
        let mut first = Vec::with_capacity(MAX_POWER + 2);
        let mut total = 0usize;
        for &count in &number {
            first.push(total);
            total = total.saturating_add(count.saturating_mul(states.len()));
        }
        first.push(total);
        Ok(Self {
            mask,
            numerators,
            dotted: bx.dotted().to_vec(),
            states,
            number,
            first,
        })
    }

    /// Length of an array of all integrals up to a degree.
    pub(crate) fn length(&self, degree: usize) -> usize {
        self.first[degree + 1]
    }

    /// Positions of one degree and dot state: the monomials in order.
    pub(crate) fn piece(&self, degree: usize, state: usize) -> std::ops::Range<usize> {
        let start = self.first[degree] + state * self.number[degree];
        start..start + self.number[degree]
    }

    /// Degrees of an array of this length.
    pub(crate) fn degrees(&self, length: usize) -> usize {
        self.first.partition_point(|&first| first < length)
    }

    /// The state of these powers of the dotted lines.
    pub(crate) fn state(&self, powers: &[u8; MAX_DOTTED]) -> Option<usize> {
        self.states.iter().position(|state| state == powers)
    }

    /// Position of a numerator monomial among those of its degree.
    fn rank(
        &self,
        shape: &SweepShape,
        exponents: impl Iterator<Item = u8>,
        degree: usize,
    ) -> usize {
        let count = self.numerators.len();
        let mut left = degree;
        let mut rank = 0usize;
        for (position, exponent) in exponents.enumerate().take(count.saturating_sub(1)) {
            left -= usize::from(exponent);
            rank += shape.below[count - 1 - position][left] as usize;
        }
        rank
    }

    /// Position of an integral of this sector.
    pub(crate) fn place(&self, shape: &SweepShape, powers: &[i16]) -> Option<usize> {
        let mut degree = 0usize;
        for &slot in &self.numerators {
            degree += usize::try_from(-powers[slot]).ok()?;
        }
        if degree > MAX_POWER {
            return None;
        }
        let mut dots = [1u8; MAX_DOTTED];
        for (entry, &line) in dots.iter_mut().zip(&self.dotted) {
            *entry = u8::try_from(powers[line]).ok()?;
        }
        for (line, &power) in powers.iter().enumerate() {
            if self.mask >> line & 1 == 1 && !self.dotted.contains(&line) && power != 1 {
                return None;
            }
        }
        let state = self.state(&dots)?;
        let rank = self.rank(
            shape,
            self.numerators.iter().map(|&slot| (-powers[slot]) as u8),
            degree,
        );
        Some(self.piece(degree, state).start + rank)
    }

    /// Visit the nonzero entries with their integrals.
    pub(crate) fn visit(&self, arith: &Arith, data: &[Fe], mut visit: impl FnMut(&Powers, Fe)) {
        let mut powers: Powers = [0; MAX_SLOTS];
        for (slot, power) in powers.iter_mut().enumerate() {
            *power = (self.mask >> slot & 1) as i8;
        }
        let mut position = 0usize;
        for degree in 0..self.degrees(data.len()) {
            for state in &self.states {
                for (&line, &power) in self.dotted.iter().zip(state) {
                    powers[line] = power as i8;
                }
                let mut exponents = [0u8; MAX_SLOTS];
                monomials(
                    &mut exponents,
                    0,
                    self.numerators.len(),
                    degree as u8,
                    &mut |exponents| {
                        let value = data[position];
                        position += 1;
                        if !arith.is_zero(value) {
                            for (&slot, &exponent) in self.numerators.iter().zip(exponents) {
                                powers[slot] = -(exponent as i8);
                            }
                            visit(&powers, value);
                        }
                    },
                );
            }
        }
        debug_assert_eq!(position, data.len());
    }

    /// The nonzero entries as a list, in the order of the packed integrals.
    pub(crate) fn list(
        &self,
        shape: &SweepShape,
        arith: &Arith,
        data: &[Fe],
    ) -> Vec<WeightedIntegral> {
        let mut terms: Vec<(u128, WeightedIntegral)> = Vec::new();
        self.visit(arith, data, |powers, value| {
            let list = powers[..shape.slots]
                .iter()
                .map(|&p| i16::from(p))
                .collect();
            terms.push((pack(powers), (list, arith.to_u64(value))));
        });
        terms.sort_by_key(|&(key, _)| key);
        terms.into_iter().map(|(_, term)| term).collect()
    }
}

/// The monomials of one degree in the order of [`Layout::rank`].
fn monomials(
    exponents: &mut [u8; MAX_SLOTS],
    position: usize,
    count: usize,
    left: u8,
    visit: &mut impl FnMut(&[u8; MAX_SLOTS]),
) {
    if count == 0 {
        if left == 0 {
            visit(exponents);
        }
        return;
    }
    if position + 1 == count {
        exponents[position] = left;
        visit(exponents);
        exponents[position] = 0;
        return;
    }
    // The rank grows with the remaining degree: the largest exponent first.
    for exponent in (0..=left).rev() {
        exponents[position] = exponent;
        monomials(exponents, position + 1, count, left - exponent, visit);
    }
    exponents[position] = 0;
}

/// Add an array to another, which grows if needed.
pub(crate) fn add_array(arith: &Arith, target: &mut Vec<Fe>, source: &[Fe]) {
    if target.len() < source.len() {
        target.resize(source.len(), arith.zero());
    }
    for (entry, &value) in target.iter_mut().zip(source) {
        *entry = arith.add(*entry, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_are_the_order_of_the_visit() {
        let mut largest = vec![1i16; 7];
        largest[1] = 3;
        largest[4] = 2;
        let shape = SweepShape::new(7, &largest, &[]).unwrap();
        for mask in [0b001_0011u64, 0b111_1111, 0b000_0001, 0b101_0110] {
            let layout = shape.layout(mask).unwrap();
            let lines = mask.count_ones() as usize;
            let count = 7 - lines;
            for degree in 0..4usize {
                let length = layout.length(degree);
                assert_eq!(
                    layout.degrees(length),
                    if count == 0 { 1 } else { degree + 1 }
                );
                let point = super::super::point::tests_arith();
                let data: Vec<Fe> = (0..length as u64).map(|v| point.from_u64(v + 1)).collect();
                let mut next = 0u64;
                layout.visit(&point, &data, |powers, value| {
                    next += 1;
                    assert_eq!(point.to_u64(value), next);
                    let list: Vec<i16> = powers[..7].iter().map(|&p| i16::from(p)).collect();
                    assert_eq!(layout.place(&shape, &list), Some(next as usize - 1));
                });
                assert_eq!(next as usize, length);
            }
        }
        // Powers beyond the largest ones have no place.
        let layout = shape.layout(0b001_0011).unwrap();
        assert!(layout.place(&shape, &[1, 4, 0, 0, 1, 0, 0]).is_none());
        assert!(layout.place(&shape, &[2, 1, 0, 0, 1, 0, 0]).is_none());
        assert!(layout.place(&shape, &[1, 3, -2, 0, 2, 0, -1]).is_some());
        // A margin in sectors of three lines.
        let wider = SweepShape::new(7, &largest, &[0, 0, 0, 1]).unwrap();
        let layout = wider.layout(0b001_0011).unwrap();
        assert!(layout.place(&wider, &[1, 4, 0, 0, 1, 0, 0]).is_some());
        assert!(layout.place(&wider, &[2, 1, 0, 0, 1, 0, 0]).is_none());
        let layout = wider.layout(0b000_0011).unwrap();
        assert!(layout.place(&wider, &[1, 4, 0, 0, 0, 0, 0]).is_none());
    }
}
