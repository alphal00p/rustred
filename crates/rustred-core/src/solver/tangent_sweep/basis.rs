//! A fixed set of independent terminals, and sums written on it.
//!
//! The terminals of a sweep are the free integrals of its sectors. They obey a
//! few relations that no single sector sees. The coefficients of a sum on
//! dependent terminals are not determined, and reconstruct badly; so every
//! value is written on one fixed set, the same at every point.

use std::collections::{BTreeSet, HashMap};

use super::super::SolverError;
use super::sweep::Terminals;

/// A fixed set of independent terminals.
#[derive(Clone, Debug)]
pub struct TerminalBasis {
    kept: Vec<Vec<i16>>,
    position: HashMap<Vec<i16>, usize>,
}

/// Sums on a [`TerminalBasis`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expressed {
    /// Per sum: the coefficients of the terminals of the basis, in its order.
    pub coefficients: Vec<Vec<u64>>,
    /// Relations that eliminated a terminal.
    pub relations: usize,
    /// Relations that vanished on the basis after the elimination: each of them
    /// is a check.
    pub checks: usize,
}

impl TerminalBasis {
    /// The terminals must be distinct.
    pub fn new(kept: Vec<Vec<i16>>) -> Result<Self, SolverError> {
        let mut position = HashMap::with_capacity(kept.len());
        for (index, terminal) in kept.iter().enumerate() {
            if position.insert(terminal.clone(), index).is_some() {
                return Err(SolverError::InvalidInput(format!(
                    "the terminal {terminal:?} is given twice"
                )));
            }
        }
        Ok(Self { kept, position })
    }

    pub fn terminals(&self) -> &[Vec<i16>] {
        &self.kept
    }

    /// Write sums of terminals on the basis, with the relations (sums that are
    /// zero).
    ///
    /// Every terminal outside the basis must be eliminated by the relations,
    /// and the relations must leave none among the terminals of the basis:
    /// otherwise the basis does not fit, which is an error and not a result.
    pub fn express(
        &self,
        prime: u64,
        sums: &[Terminals],
        relations: &[Terminals],
    ) -> Result<Expressed, SolverError> {
        let modulus = u128::from(prime);
        let mul = |a: u64, b: u64| (u128::from(a) * u128::from(b) % modulus) as u64;
        let sub = |a: u64, b: u64| {
            if a >= b { a - b } else { a + (prime - b) }
        };
        // The columns: the other terminals first, then the basis.
        let other: BTreeSet<&Vec<i16>> = sums
            .iter()
            .chain(relations)
            .flat_map(|sum| sum.keys())
            .filter(|terminal| !self.position.contains_key(*terminal))
            .collect();
        let outside = other.len();
        let column: HashMap<&Vec<i16>, usize> = other
            .iter()
            .enumerate()
            .map(|(index, terminal)| (*terminal, index))
            .collect();
        let names: Vec<&Vec<i16>> = other.into_iter().collect();
        let dense = |sum: &Terminals| -> Vec<u64> {
            let mut row = vec![0u64; outside + self.kept.len()];
            for (terminal, &value) in sum {
                let index = match self.position.get(terminal) {
                    Some(index) => outside + index,
                    None => column[terminal],
                };
                row[index] = value % prime;
            }
            row
        };
        let mut pivots: Vec<(usize, Vec<u64>)> = Vec::new();
        let reduce = |row: &mut Vec<u64>, pivots: &[(usize, Vec<u64>)]| {
            for (pivot, other) in pivots {
                let factor = row[*pivot];
                if factor != 0 {
                    for (entry, &value) in row.iter_mut().zip(other) {
                        if value != 0 {
                            *entry = sub(*entry, mul(factor, value));
                        }
                    }
                }
            }
        };
        let mut checks = 0;
        for (index, relation) in relations.iter().enumerate() {
            let mut row = dense(relation);
            reduce(&mut row, &pivots);
            let Some(pivot) = row[..outside].iter().position(|&value| value != 0) else {
                if let Some(bad) = row[outside..].iter().position(|&value| value != 0) {
                    return Err(SolverError::Certification(format!(
                        "relation {index} is a relation among the terminals of the basis, for example {:?}",
                        self.kept[bad]
                    )));
                }
                checks += usize::from(!relation.is_empty());
                continue;
            };
            let scale = inverse(row[pivot], prime);
            for entry in &mut row {
                *entry = mul(*entry, scale);
            }
            // Keep the rows reduced against each other.
            for (_, other) in &mut pivots {
                let factor = other[pivot];
                if factor != 0 {
                    for (entry, &value) in other.iter_mut().zip(&row) {
                        if value != 0 {
                            *entry = sub(*entry, mul(factor, value));
                        }
                    }
                }
            }
            pivots.push((pivot, row));
        }
        let mut coefficients = Vec::with_capacity(sums.len());
        for (index, sum) in sums.iter().enumerate() {
            let mut row = dense(sum);
            reduce(&mut row, &pivots);
            if let Some(bad) = row[..outside].iter().position(|&value| value != 0) {
                return Err(SolverError::Certification(format!(
                    "sum {index} keeps the terminal {:?}, which is not in the basis",
                    names[bad]
                )));
            }
            coefficients.push(row.split_off(outside));
        }
        Ok(Expressed {
            coefficients,
            relations: pivots.len(),
            checks,
        })
    }
}

/// The inverse of a nonzero residue.
fn inverse(value: u64, prime: u64) -> u64 {
    let modulus = u128::from(prime);
    let (mut base, mut exponent, mut result) = (u128::from(value), prime - 2, 1u128);
    while exponent > 0 {
        if exponent & 1 == 1 {
            result = result * base % modulus;
        }
        base = base * base % modulus;
        exponent >>= 1;
    }
    result as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIME: u64 = 2_305_843_009_213_693_951;

    fn sum(terms: &[(i16, i64)]) -> Terminals {
        terms
            .iter()
            .map(|&(name, value)| {
                (
                    vec![name],
                    if value < 0 {
                        PRIME - value.unsigned_abs()
                    } else {
                        value as u64
                    },
                )
            })
            .collect()
    }

    #[test]
    fn sums_are_written_on_the_basis_or_refused() {
        let basis = TerminalBasis::new(vec![vec![1], vec![2]]).unwrap();
        // 3 = 1 + 2 * 2, 4 = 3 - 1 (given as combinations, and one more).
        let relations = [
            sum(&[(3, 1), (4, 1), (1, -1), (2, -4)]),
            sum(&[(4, 2), (3, -2), (1, 2)]),
            sum(&[(3, 3), (1, -3), (2, -6)]),
            sum(&[]),
        ];
        let out = basis
            .express(PRIME, &[sum(&[(3, 1), (4, 5), (1, 7)])], &relations)
            .unwrap();
        // 3 -> 1 + 2*2; 4 -> 2*2: 1 + 2 [2] + 10 [2] + 7 = 8 [1] + 12 [2].
        assert_eq!(out.coefficients, vec![vec![8, 12]]);
        assert_eq!((out.relations, out.checks), (2, 1));
        // A terminal that no relation eliminates.
        assert!(basis.express(PRIME, &[sum(&[(5, 1)])], &relations).is_err());
        // A relation among the terminals of the basis.
        let bad = [sum(&[(1, 1), (2, 1)])];
        assert!(basis.express(PRIME, &[sum(&[(1, 1)])], &bad).is_err());
        // A terminal that is given twice.
        assert!(TerminalBasis::new(vec![vec![1], vec![1]]).is_err());
    }
}
