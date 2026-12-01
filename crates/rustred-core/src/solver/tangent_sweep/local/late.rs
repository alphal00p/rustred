//! The late relations of a box: a dense system on its parameters, factorised as
//! the relations come.

use rayon::prelude::*;

use super::super::point::{Arith, Fe};

/// Rows that are eliminated together.
const BLOCK: usize = 64;

/// Relations between parameters, as `lower * rows`.
#[derive(Default)]
pub(super) struct LateBasis {
    /// One on the own pivot, zero on the pivots of the rows before. (A row ends
    /// with the parameters that there were; later ones have no weight.)
    rows: Vec<Vec<Fe>>,
    pivots: Vec<usize>,
    /// Per relation: its factors on the rows before and on its own.
    lower: Vec<Vec<Fe>>,
}

/// A relation while it is eliminated.
pub(super) struct Candidate {
    /// What is left of it.
    pub(super) values: Vec<Fe>,
    factors: Vec<Fe>,
}

impl LateBasis {
    #[cfg(test)]
    fn len(&self) -> usize {
        self.rows.len()
    }

    /// Eliminate relations, side by side.
    pub(super) fn eliminate(&self, arith: &Arith, relations: Vec<Vec<Fe>>) -> Vec<Candidate> {
        let mut candidates: Vec<Candidate> = relations
            .into_iter()
            .map(|values| Candidate {
                values,
                factors: Vec::with_capacity(self.rows.len() + BLOCK),
            })
            .collect();
        // Block by block, so that the rows of a block stay in the caches.
        for (block, pivots) in self.rows.chunks(BLOCK).zip(self.pivots.chunks(BLOCK)) {
            candidates.par_iter_mut().for_each(|candidate| {
                for (row, &pivot) in block.iter().zip(pivots) {
                    candidate.subtract(arith, row, pivot);
                }
            });
        }
        candidates
    }

    /// Add the first candidate, with a pivot on which something is left, and
    /// eliminate it from the others.
    pub(super) fn add(
        &mut self,
        arith: &Arith,
        candidate: Candidate,
        pivot: usize,
        others: &mut [Candidate],
    ) -> Option<()> {
        let Candidate {
            mut values,
            mut factors,
        } = candidate;
        let own = values[pivot];
        arith.scale(&mut values, arith.inv(own)?);
        factors.push(own);
        others
            .par_iter_mut()
            .for_each(|other| other.subtract(arith, &values, pivot));
        self.rows.push(values);
        self.pivots.push(pivot);
        self.lower.push(factors);
        Some(())
    }

    /// Fix the pivots so that the relations hold; `values` per parameter.
    pub(super) fn fix(&self, arith: &Arith, values: &mut [Fe]) {
        for (row, &pivot) in self.rows.iter().zip(&self.pivots).rev() {
            values[pivot] = arith.zero();
            let mut sum = arith.zero();
            for (weight, &value) in row.iter().zip(values.iter()) {
                if !arith.is_zero(*weight) {
                    sum = arith.add_mul(sum, *weight, value);
                }
            }
            values[pivot] = arith.neg(sum);
        }
    }

    /// The combination of the relations (as they were given) whose weights on
    /// the pivots are those of `weights` (per parameter).
    pub(super) fn combination(&self, arith: &Arith, mut weights: Vec<Fe>) -> Vec<Fe> {
        let mut combination = Vec::with_capacity(self.rows.len());
        for (row, &pivot) in self.rows.iter().zip(&self.pivots) {
            let value = weights[pivot];
            if !arith.is_zero(value) {
                arith.axpy(&mut weights[..row.len()], row, arith.neg(value));
            }
            combination.push(value);
        }
        for (position, lower) in self.lower.iter().enumerate().rev() {
            let (before, own) = combination.split_at_mut(position);
            if arith.is_zero(own[0]) {
                continue;
            }
            // The diagonal is not zero: it was inverted before.
            let inverse = arith.inv(lower[position]).unwrap_or(arith.zero());
            own[0] = arith.mul(own[0], inverse);
            arith.axpy(before, &lower[..position], arith.neg(own[0]));
        }
        combination
    }
}

impl Candidate {
    fn subtract(&mut self, arith: &Arith, row: &[Fe], pivot: usize) {
        let value = self.values[pivot];
        self.factors.push(value);
        if !arith.is_zero(value) {
            arith.axpy(&mut self.values[..row.len()], row, arith.neg(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::point::tests_arith;
    use super::*;

    #[test]
    fn relations_are_factorised() {
        let arith = tests_arith();
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            arith.from_u64(state)
        };
        let parameters = 200;
        let mut basis = LateBasis::default();
        let mut given: Vec<Vec<Fe>> = Vec::new();
        // Batches; the number of parameters grows, every seventh relation
        // depends on two others.
        for (size, count) in [(90, 20), (90, 1), (150, 70), (parameters, 80)] {
            let batch: Vec<Vec<Fe>> = (0..count)
                .map(|index| {
                    if index % 7 == 6 && given.len() > 2 {
                        let (a, b) = (&given[index % given.len()], &given[0]);
                        let mut row = vec![arith.zero(); size];
                        arith.axpy(&mut row[..a.len()], a, arith.from_u64(3));
                        arith.axpy(&mut row[..b.len()], b, arith.from_u64(5));
                        return row;
                    }
                    (0..size).map(|_| next()).collect()
                })
                .collect();
            let mut candidates = basis.eliminate(&arith, batch.clone());
            let mut raw = batch.into_iter();
            while !candidates.is_empty() {
                let candidate = candidates.remove(0);
                let row = raw.next().unwrap();
                let pivot = candidate.values.iter().rposition(|v| !arith.is_zero(*v));
                if let Some(pivot) = pivot {
                    basis
                        .add(&arith, candidate, pivot, &mut candidates)
                        .unwrap();
                    given.push(row);
                }
            }
        }
        assert_eq!(basis.len(), given.len());
        assert!(given.len() > 120 && given.len() < 171);
        // The pivots are fixed so that every relation holds.
        let mut values: Vec<Fe> = (0..parameters).map(|_| next()).collect();
        basis.fix(&arith, &mut values);
        for row in &given {
            let sum = row
                .iter()
                .zip(&values)
                .fold(arith.zero(), |sum, (a, b)| arith.add_mul(sum, *a, *b));
            assert!(arith.is_zero(sum));
        }
        // The combination has the given weights on the pivots.
        let weights: Vec<Fe> = (0..parameters).map(|_| next()).collect();
        let combination = basis.combination(&arith, weights.clone());
        let mut total = vec![arith.zero(); parameters];
        for (row, &factor) in given.iter().zip(&combination) {
            arith.axpy(&mut total[..row.len()], row, factor);
        }
        for &pivot in &basis.pivots {
            assert_eq!(arith.to_u64(total[pivot]), arith.to_u64(weights[pivot]));
        }
    }
}
