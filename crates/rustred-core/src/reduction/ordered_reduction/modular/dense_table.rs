//! memlow1 (coordinator's item (i), 2026-12-03): the dense polynomial step
//! coefficients of a trace, stored once and compactly for the replays. One
//! `i64` word per integer coefficient (numerator then denominator, ascending
//! degrees) and two start offsets per polynomial; an integer that is not a
//! machine word (Symbolica `Integer::Double` / `Large`, or `i64::MIN`) is kept
//! aside by its position. A `DenseRational` holds two vectors of `Integer`
//! (32 B per coefficient, two allocations per polynomial): about 4x more.
//! The replays reduce the words modulo their prime ([`DenseTable::reduce_append`]);
//! the t-adic path and the diagnostics rebuild the `DenseRational` that was
//! pushed (the same `Integer` variants: the trace digest is unchanged).
use symbolica::domains::finite_field::Zp64;
use symbolica::prelude::Integer;

use super::field::{DenseRational, Fe, reduce};

/// The word of an integer kept in `large`.
const ESCAPE: i64 = i64::MIN;

#[derive(Clone, Debug, Default)]
pub(super) struct DenseTable {
    /// Per polynomial: the word positions where its numerator and its
    /// denominator start; a denominator ends where the next numerator starts.
    starts: Vec<(u64, u64)>,
    words: Vec<i64>,
    /// (word position, integer) of the escaped words, by position.
    large: Vec<(u64, Integer)>,
}

impl DenseTable {
    pub(super) fn with_capacity(polynomials: usize) -> Self {
        Self {
            starts: Vec::with_capacity(polynomials),
            ..Self::default()
        }
    }

    pub(super) fn len(&self) -> usize {
        self.starts.len()
    }

    fn push_integers(&mut self, integers: &[Integer]) {
        for integer in integers {
            match integer {
                Integer::Single(value) if *value != ESCAPE => self.words.push(*value),
                _ => {
                    self.large.push((self.words.len() as u64, integer.clone()));
                    self.words.push(ESCAPE);
                }
            }
        }
    }

    /// Append the next polynomial (an empty one where a lift needs no dense
    /// form).
    pub(super) fn push(&mut self, rational: &DenseRational) {
        let numerator = self.words.len() as u64;
        self.push_integers(&rational.numerator);
        let denominator = self.words.len() as u64;
        self.push_integers(&rational.denominator);
        self.starts.push((numerator, denominator));
    }

    /// Where polynomial `index` ends.
    fn end(&self, index: usize) -> u64 {
        self.starts
            .get(index + 1)
            .map_or(self.words.len() as u64, |&(numerator, _)| numerator)
    }

    /// The first escaped word at or after `position`.
    fn large_from(&self, position: u64) -> usize {
        self.large.partition_point(|(at, _)| *at < position)
    }

    /// Append the coefficients of polynomial `index` reduced modulo `field`'s
    /// prime to `out` (numerator then denominator, ascending); returns where
    /// the denominator starts in `out`.
    pub(super) fn reduce_append(&self, index: usize, field: &Zp64, out: &mut Vec<Fe>) -> usize {
        let (numerator, denominator) = self.starts[index];
        let end = self.end(index);
        let mut escaped = self.large_from(numerator);
        let mut split = out.len();
        for position in numerator..end {
            if position == denominator {
                split = out.len();
            }
            let word = self.words[position as usize];
            out.push(if word == ESCAPE {
                let (_, integer) = &self.large[escaped];
                escaped += 1;
                reduce(field, integer)
            } else {
                reduce(field, &Integer::Single(word))
            });
        }
        if denominator == end {
            split = out.len();
        }
        split
    }

    /// Polynomial `index` as it was pushed.
    pub(super) fn dense(&self, index: usize) -> DenseRational {
        let (numerator, denominator) = self.starts[index];
        let end = self.end(index);
        let mut escaped = self.large_from(numerator);
        let mut integers = |from: u64, to: u64| {
            (from..to)
                .map(|position| match self.words[position as usize] {
                    ESCAPE => {
                        let integer = self.large[escaped].1.clone();
                        escaped += 1;
                        integer
                    }
                    word => Integer::Single(word),
                })
                .collect::<Vec<_>>()
        };
        let numerator = integers(numerator, denominator);
        let denominator = integers(denominator, end);
        DenseRational {
            numerator,
            denominator,
        }
    }

    /// Give back the capacity the appends left over (review fix 3).
    pub(super) fn shrink_to_fit(&mut self) {
        self.starts.shrink_to_fit();
        self.words.shrink_to_fit();
        self.large.shrink_to_fit();
    }

    /// Bytes held (statistics).
    pub(super) fn bytes(&self) -> usize {
        self.starts.capacity() * std::mem::size_of::<(u64, u64)>()
            + self.words.capacity() * 8
            + self.large.capacity() * std::mem::size_of::<(u64, Integer)>()
    }

    /// Tests: replace polynomial `index` (the table is rebuilt).
    #[cfg(test)]
    pub(super) fn replace(&mut self, index: usize, rational: DenseRational) {
        let mut all: Vec<DenseRational> = (0..self.len()).map(|i| self.dense(i)).collect();
        all[index] = rational;
        *self = all.into();
    }
}

impl From<Vec<DenseRational>> for DenseTable {
    fn from(polynomials: Vec<DenseRational>) -> Self {
        let mut table = Self::with_capacity(polynomials.len());
        for polynomial in &polynomials {
            table.push(polynomial);
        }
        table
    }
}

#[cfg(test)]
mod tests {
    use symbolica::domains::Ring;

    use super::*;

    /// A double-word integer and a multi-precision one (products normalise
    /// their variant).
    fn double() -> Integer {
        Integer::from(i64::MAX) * Integer::from(3i64)
    }

    fn large() -> Integer {
        Integer::from(i64::MAX) * Integer::from(i64::MAX) * Integer::from(-7i64)
    }

    /// Every polynomial comes back as pushed (word, i64::MIN, double and large
    /// integers, empty and constant polynomials), and its reduced coefficients
    /// are those of the old dense form.
    #[test]
    fn the_table_returns_what_was_pushed_and_reduces_it_exactly() {
        let polynomials = vec![
            DenseRational {
                numerator: vec![Integer::from(3i64), Integer::from(-7i64)],
                denominator: vec![Integer::from(1i64)],
            },
            DenseRational {
                numerator: vec![],
                denominator: vec![],
            },
            DenseRational {
                numerator: vec![Integer::from(i64::MIN), double()],
                denominator: vec![large(), Integer::from(0i64), Integer::from(5i64)],
            },
            DenseRational {
                numerator: vec![Integer::from(i64::MAX)],
                denominator: vec![Integer::from(-1i64), Integer::from(1i64)],
            },
        ];
        let table = DenseTable::from(polynomials.clone());
        assert_eq!(table.len(), 4);
        let field = Zp64::new(1_000_000_007);
        for (index, polynomial) in polynomials.iter().enumerate() {
            let back = table.dense(index);
            assert_eq!(back.numerator, polynomial.numerator);
            assert_eq!(back.denominator, polynomial.denominator);
            let mut out = vec![field.zero()];
            let split = table.reduce_append(index, &field, &mut out);
            let expected: Vec<Fe> = polynomial
                .numerator
                .iter()
                .chain(&polynomial.denominator)
                .map(|c| reduce(&field, c))
                .collect();
            assert_eq!(&out[1..], &expected[..]);
            assert_eq!(split, 1 + polynomial.numerator.len());
        }
    }
}
