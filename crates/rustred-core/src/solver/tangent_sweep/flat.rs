//! Flat arrays of the integrals of one sector, for the demands that the
//! sectors hand down.
//!
//! The relations never raise a denominator power, so a sector hands down
//! integrals whose powers are bounded by those of its own box, and the integrals
//! of a child are a box: by numerator degree, then dot state, then the numerator
//! monomial ([`Layout`]). A degree more is an appended piece, so the arrays grow
//! with the degree that arrives. Parents with different dotted lines use
//! different layouts of a child; the arrays are brought together when the child
//! is reduced ([`Bundle`]).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use super::super::SolverError;
use super::boxes::{MAX_DOTTED, MAX_POWER, MAX_SLOTS, Powers, SectorBox, pack};
use super::local::WeightedIntegral;
use super::point::{Arith, Fe};

/// A sector and its dotted lines with their largest powers.
type LayoutKey = (u64, Vec<(usize, usize)>);

/// The layouts of the sectors of a family.
pub(crate) struct SweepShape {
    slots: usize,
    /// `[k][t]`: monomials of `k` variables of a degree below `t`, which is
    /// the number of monomials of `k + 1` variables of degree `t - 1`.
    below: Vec<Vec<u32>>,
    layouts: RwLock<HashMap<LayoutKey, Arc<Layout>>>,
}

impl SweepShape {
    pub(crate) fn new(slots: usize) -> Self {
        let mut below = vec![vec![0u32; MAX_POWER + 2]; MAX_SLOTS + 1];
        // below[k][t] = below[k][t - 1] + (monomials of k variables of degree t - 1)
        for (variables, row) in below.iter_mut().enumerate().skip(1) {
            for (t, entry) in row.iter_mut().enumerate().skip(1) {
                *entry = binomial(t - 1 + variables, variables);
            }
        }
        Self {
            slots,
            below,
            layouts: RwLock::new(HashMap::new()),
        }
    }

    /// The layout of a sector with these largest powers of its lines (`dotted`
    /// may name further lines and powers of one).
    pub(crate) fn layout(
        &self,
        mask: u64,
        dotted: &[(usize, usize)],
    ) -> Result<Arc<Layout>, SolverError> {
        let mut own: Vec<(usize, usize)> = dotted
            .iter()
            .copied()
            .filter(|&(line, power)| mask >> line & 1 == 1 && power > 1)
            .collect();
        own.sort_unstable();
        let key = (mask, own);
        if let Some(layout) = self.layouts.read().expect("layouts").get(&key) {
            return Ok(layout.clone());
        }
        let layout = Arc::new(Layout::new(self, mask, &key.1)?);
        self.layouts
            .write()
            .expect("layouts")
            .insert(key, layout.clone());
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
    largest: Vec<(usize, usize)>,
    pub(crate) states: Vec<[u8; MAX_DOTTED]>,
    /// Monomials per degree.
    number: Vec<usize>,
    /// First position of a degree.
    first: Vec<usize>,
}

impl Layout {
    fn new(shape: &SweepShape, mask: u64, dotted: &[(usize, usize)]) -> Result<Self, SolverError> {
        let lines: Vec<usize> = (0..shape.slots).filter(|s| mask >> s & 1 == 1).collect();
        let (own, numerators, states) = if lines.is_empty() {
            // Polynomials: they vanish, and only a certificate looks at them.
            (
                Vec::new(),
                (0..shape.slots).collect(),
                vec![[1; MAX_DOTTED]],
            )
        } else {
            // The states of the box of the sector, in the box's order.
            let bx = SectorBox::new(shape.slots, &lines, dotted, 0, None)?;
            let states: Vec<[u8; MAX_DOTTED]> = (0..bx.state_count())
                .map(|state| *bx.state(state))
                .collect();
            (bx.dotted().to_vec(), bx.numerators().to_vec(), states)
        };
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
            dotted: own,
            largest: dotted.to_vec(),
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

    /// Raise the largest powers (per slot) and the degree to those of the
    /// nonzero entries.
    pub(crate) fn measure(
        &self,
        arith: &Arith,
        data: &[Fe],
        largest: &mut [i16],
        rank: &mut usize,
    ) {
        for degree in 0..self.degrees(data.len()) {
            for (state, powers) in self.states.iter().enumerate() {
                let piece = &data[self.piece(degree, state)];
                if piece.iter().all(|&value| arith.is_zero(value)) {
                    continue;
                }
                *rank = (*rank).max(degree);
                for (&line, &power) in self.dotted.iter().zip(powers) {
                    largest[line] = largest[line].max(i16::from(power));
                }
            }
        }
    }

    /// Add an array of another layout of the same sector; its nonzero entries
    /// must have a place in this one.
    fn add_from(
        &self,
        arith: &Arith,
        target: &mut Vec<Fe>,
        other: &Layout,
        data: &[Fe],
    ) -> Result<(), SolverError> {
        for degree in 0..other.degrees(data.len()) {
            for (state, powers) in other.states.iter().enumerate() {
                let piece = &data[other.piece(degree, state)];
                if piece.iter().all(|&value| arith.is_zero(value)) {
                    continue;
                }
                let mut own = [1u8; MAX_DOTTED];
                let mut inside = true;
                for (&line, &power) in other.dotted.iter().zip(powers) {
                    match self.dotted.iter().position(|&dotted| dotted == line) {
                        Some(position) => own[position] = power,
                        None => inside &= power == 1,
                    }
                }
                let place = self.state(&own).filter(|_| inside).ok_or_else(|| {
                    SolverError::Certification("internal: a demand without a place".into())
                })?;
                let range = self.piece(degree, place);
                if target.len() < range.end {
                    target.resize(self.length(degree), arith.zero());
                }
                for (entry, &value) in target[range].iter_mut().zip(piece) {
                    *entry = arith.add(*entry, value);
                }
            }
        }
        Ok(())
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

/// Arrays of one sector, in different layouts.
pub(crate) type Bundle = Vec<(Arc<Layout>, Vec<Fe>)>;

/// Add an array to a bundle.
pub(crate) fn add_to_bundle(
    arith: &Arith,
    bundle: &mut Bundle,
    layout: &Arc<Layout>,
    array: Vec<Fe>,
) {
    match bundle
        .iter_mut()
        .find(|(own, _)| own.largest == layout.largest)
    {
        Some((_, own)) if own.is_empty() => *own = array,
        Some((_, own)) => add_array(arith, own, &array),
        None => bundle.push((layout.clone(), array)),
    }
}

/// The arrays of a bundle in one layout.
pub(crate) fn unite(
    arith: &Arith,
    bundle: &Bundle,
    layout: &Layout,
) -> Result<Vec<Fe>, SolverError> {
    if let [(own, array)] = &bundle[..]
        && own.largest == layout.largest
    {
        return Ok(array.clone());
    }
    let mut united = Vec::new();
    for (own, array) in bundle {
        layout.add_from(arith, &mut united, own, array)?;
    }
    Ok(united)
}

/// Add an array to another, which grows if needed.
fn add_array(arith: &Arith, target: &mut Vec<Fe>, source: &[Fe]) {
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
        let dots = [(1usize, 3usize), (4, 2)];
        let shape = SweepShape::new(7);
        let arith = super::super::point::tests_arith();
        for mask in [0b001_0011u64, 0b111_1111, 0b000_0001, 0b101_0110] {
            let layout = shape.layout(mask, &dots).unwrap();
            let lines = mask.count_ones() as usize;
            let count = 7 - lines;
            for degree in 0..4usize {
                let length = layout.length(degree);
                assert_eq!(
                    layout.degrees(length),
                    if count == 0 { 1 } else { degree + 1 }
                );
                let data: Vec<Fe> = (0..length as u64).map(|v| arith.from_u64(v + 1)).collect();
                let mut next = 0u64;
                layout.visit(&arith, &data, |powers, value| {
                    next += 1;
                    assert_eq!(arith.to_u64(value), next);
                    let list: Vec<i16> = powers[..7].iter().map(|&p| i16::from(p)).collect();
                    assert_eq!(layout.place(&shape, &list), Some(next as usize - 1));
                });
                assert_eq!(next as usize, length);
            }
        }
        // Powers beyond the largest ones have no place.
        let layout = shape.layout(0b001_0011, &dots).unwrap();
        assert!(layout.place(&shape, &[1, 4, 0, 0, 1, 0, 0]).is_none());
        assert!(layout.place(&shape, &[2, 1, 0, 0, 1, 0, 0]).is_none());
        assert!(layout.place(&shape, &[1, 3, -2, 0, 2, 0, -1]).is_some());
    }

    #[test]
    fn arrays_of_different_layouts_unite() {
        let shape = SweepShape::new(7);
        let arith = super::super::point::tests_arith();
        let mask = 0b001_0011;
        let (a, b) = (
            shape.layout(mask, &[(1, 3)]).unwrap(),
            shape.layout(mask, &[(0, 2), (4, 1)]).unwrap(),
        );
        assert!(Arc::ptr_eq(&b, &shape.layout(mask, &[(0, 2)]).unwrap()));
        let data = |layout: &Layout, integrals: &[(&[i16], u64)]| {
            let mut data = vec![arith.zero(); layout.length(2)];
            for (powers, value) in integrals {
                data[layout.place(&shape, powers).unwrap()] = arith.from_u64(*value);
            }
            data
        };
        let mut bundle = Bundle::new();
        let first = data(
            &a,
            &[(&[1, 3, -1, 0, 1, 0, 0], 5), (&[1, 1, 0, 0, 1, 0, 0], 2)],
        );
        add_to_bundle(&arith, &mut bundle, &a, first.clone());
        add_to_bundle(&arith, &mut bundle, &a, first);
        let second = data(
            &b,
            &[(&[2, 1, 0, -1, 1, 0, 0], 7), (&[1, 1, 0, 0, 1, 0, 0], 9)],
        );
        add_to_bundle(&arith, &mut bundle, &b, second);
        assert_eq!(bundle.len(), 2);
        let (mut largest, mut rank) = (vec![1i16; 7], 0);
        for (layout, array) in &bundle {
            layout.measure(&arith, array, &mut largest, &mut rank);
        }
        assert_eq!((&largest[..], rank), (&[2i16, 3, 1, 1, 1, 1, 1][..], 1));
        let both = shape.layout(mask, &[(0, 2), (1, 3)]).unwrap();
        let united = unite(&arith, &bundle, &both).unwrap();
        let list = both.list(&shape, &arith, &united);
        let expected: Vec<(Vec<i16>, u64)> = vec![
            (vec![1, 1, 0, 0, 1, 0, 0], 13),
            (vec![1, 3, -1, 0, 1, 0, 0], 10),
            (vec![2, 1, 0, -1, 1, 0, 0], 7),
        ];
        let mut list = list;
        list.sort();
        assert_eq!(list, expected);
        // A layout without room for them.
        assert!(unite(&arith, &bundle, &a).is_err());
    }
}
