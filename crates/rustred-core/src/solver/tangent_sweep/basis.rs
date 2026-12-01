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

    /// An independent set for sums of terminals: in every relation the most
    /// complex terminal is eliminated (lines, numerator degree, dots, powers).
    /// Coefficients on the simple terminals have the lower degrees in the
    /// dimension. Terminals that only the relations contain are eliminated
    /// first. The set holds the terminals of the sums that no relation
    /// eliminates, the most complex ones first.
    pub fn choose(
        prime: u64,
        sums: &[Terminals],
        relations: &[Terminals],
    ) -> Result<Self, SolverError> {
        Self::choose_avoiding(prime, sums, relations, &BTreeSet::new())
    }

    /// As [`Self::choose`], without the terminals `avoid`: they are eliminated
    /// first, whatever terminals only the relations have. The set holds the
    /// terminals that the sums then need. An avoided terminal that the relations
    /// do not eliminate is an error.
    pub fn choose_avoiding(
        prime: u64,
        sums: &[Terminals],
        relations: &[Terminals],
        avoid: &BTreeSet<Vec<i16>>,
    ) -> Result<Self, SolverError> {
        let wanted: BTreeSet<&Vec<i16>> = sums.iter().flat_map(|sum| sum.keys()).collect();
        let class = |terminal: &Vec<i16>| {
            if avoid.is_empty() {
                wanted.contains(terminal)
            } else {
                !avoid.contains(terminal)
            }
        };
        let complexity = |terminal: &[i16]| {
            let lines = terminal.iter().filter(|&&power| power > 0).count();
            let degree: i32 = terminal.iter().map(|&p| i32::from(-p.min(0))).sum();
            let dots: i32 = terminal.iter().map(|&p| i32::from(p.max(1) - 1)).sum();
            (lines, degree, dots)
        };
        let mut columns: Vec<&Vec<i16>> = sums
            .iter()
            .chain(relations)
            .flat_map(|sum| sum.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        columns.sort_by(|a, b| {
            (class(a), std::cmp::Reverse(complexity(a)))
                .cmp(&(class(b), std::cmp::Reverse(complexity(b))))
                .then_with(|| b.cmp(a))
        });
        let column: HashMap<&Vec<i16>, usize> = columns
            .iter()
            .enumerate()
            .map(|(index, terminal)| (*terminal, index))
            .collect();
        let mut rows: Vec<Vec<u64>> = relations
            .iter()
            .map(|relation| {
                let mut row = vec![0u64; columns.len()];
                for (terminal, &value) in relation {
                    row[column[terminal]] = value % prime;
                }
                row
            })
            .collect();
        let field = Residues(prime);
        let mut eliminated = vec![false; columns.len()];
        let mut done = 0;
        for (index, eliminated) in eliminated.iter_mut().enumerate() {
            let Some(found) = (done..rows.len()).find(|&row| rows[row][index] != 0) else {
                continue;
            };
            rows.swap(done, found);
            let scale = inverse(rows[done][index], prime);
            let pivot: Vec<u64> = rows[done]
                .iter()
                .map(|&value| field.mul(value, scale))
                .collect();
            for row in &mut rows[done + 1..] {
                let factor = row[index];
                if factor != 0 {
                    field.eliminate(row, &pivot, factor);
                }
            }
            done += 1;
            *eliminated = true;
        }
        let kept: Vec<Vec<i16>> = columns
            .iter()
            .zip(eliminated)
            .filter(|(terminal, eliminated)| {
                !eliminated && (!avoid.is_empty() || wanted.contains(*terminal))
            })
            .map(|(terminal, _)| (*terminal).clone())
            .collect();
        if avoid.is_empty() {
            return Self::new(kept);
        }
        if let Some(left) = kept.iter().find(|terminal| avoid.contains(*terminal)) {
            return Err(SolverError::Certification(format!(
                "no relation eliminates the avoided terminal {left:?}"
            )));
        }
        // Those that the sums need.
        let all = Self::new(kept)?;
        let needed = all.express(prime, sums, relations)?;
        Self::new(
            all.kept
                .iter()
                .enumerate()
                .filter(|(index, _)| needed.coefficients.iter().any(|row| row[*index] != 0))
                .map(|(_, terminal)| terminal.clone())
                .collect(),
        )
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
        let field = Residues(prime);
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
                    field.eliminate(row, other, factor);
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
                *entry = field.mul(*entry, scale);
            }
            // Keep the rows reduced against each other.
            for (_, other) in &mut pivots {
                let factor = other[pivot];
                if factor != 0 {
                    field.eliminate(other, &row, factor);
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

/// Which of the relations are independent of those before them.
pub(super) fn independent(prime: u64, relations: &[Terminals]) -> Vec<bool> {
    let field = Residues(prime);
    let columns: BTreeSet<&Vec<i16>> = relations.iter().flat_map(|sum| sum.keys()).collect();
    let column: HashMap<&Vec<i16>, usize> = columns
        .into_iter()
        .enumerate()
        .map(|(index, terminal)| (terminal, index))
        .collect();
    let mut pivots: Vec<(usize, Vec<u64>)> = Vec::new();
    relations
        .iter()
        .map(|relation| {
            let mut row = vec![0u64; column.len()];
            for (terminal, &value) in relation {
                row[column[terminal]] = value % prime;
            }
            for (pivot, other) in &pivots {
                let factor = row[*pivot];
                if factor != 0 {
                    field.eliminate(&mut row, other, factor);
                }
            }
            let Some(pivot) = row.iter().position(|&value| value != 0) else {
                return false;
            };
            let scale = inverse(row[pivot], prime);
            for entry in &mut row {
                *entry = field.mul(*entry, scale);
            }
            pivots.push((pivot, row));
            true
        })
        .collect()
}

/// Residues modulo a prime.
struct Residues(u64);

impl Residues {
    fn mul(&self, a: u64, b: u64) -> u64 {
        (u128::from(a) * u128::from(b) % u128::from(self.0)) as u64
    }

    /// `row -= factor * other`.
    fn eliminate(&self, row: &mut [u64], other: &[u64], factor: u64) {
        for (entry, &value) in row.iter_mut().zip(other) {
            if value != 0 {
                let product = self.mul(factor, value);
                *entry = if *entry >= product {
                    *entry - product
                } else {
                    *entry + (self.0 - product)
                };
            }
        }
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
    fn the_most_complex_terminals_are_eliminated() {
        // Terminals of one, two and two lines, the last one with a numerator.
        let (a, b, c, d) = (
            vec![1i16, 0, 0],
            vec![1, 1, 0],
            vec![1, 1, -1],
            vec![2, 1, 0],
        );
        let sum = |terms: &[(&Vec<i16>, u64)]| -> Terminals {
            terms
                .iter()
                .map(|&(terminal, value)| (terminal.clone(), value))
                .collect()
        };
        let sums = [sum(&[(&a, 1), (&b, 2), (&c, 3)])];
        // d only in the relations: eliminated first, then c (the numerator).
        let relations = [
            sum(&[(&d, 1), (&b, 5)]),
            sum(&[(&d, 1), (&c, 7), (&b, 1), (&a, 1)]),
        ];
        let basis = TerminalBasis::choose(PRIME, &sums, &relations).unwrap();
        assert_eq!(basis.terminals(), [b.clone(), a.clone()]);
        let out = basis.express(PRIME, &sums, &relations).unwrap();
        // 7 c = 4 b - a, so 3 c = (12 b - 3 a) / 7.
        let seventh = inverse(7, PRIME);
        let product = |x: u64, y: u64| (u128::from(x) * u128::from(y) % u128::from(PRIME)) as u64;
        assert_eq!(
            out.coefficients[0],
            [
                (2 + product(12, seventh)) % PRIME,
                (1 + PRIME - product(3, seventh)) % PRIME
            ]
        );
        // Without a relation, every terminal of the sums.
        let all = TerminalBasis::choose(PRIME, &sums, &[]).unwrap();
        assert_eq!(all.terminals(), [c, b, a]);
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
