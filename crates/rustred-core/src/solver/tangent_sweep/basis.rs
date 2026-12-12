//! A fixed set of independent terminals, and sums written on it.
//!
//! The terminals of a sweep are the free integrals of its sectors. They obey a
//! few relations that no single sector sees. The coefficients of a sum on
//! dependent terminals are not determined, and reconstruct badly; so every
//! value is written on one fixed set, the same at every point.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rand::{Rng, SeedableRng};

use super::super::SolverError;
use super::structure::REFUSED;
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

/// T6 batch 2: sums on a [`TerminalBasis`] as truncated series in `t = d - d0`
/// ([`TerminalBasis::express_series`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpressedSeries {
    /// Orders of every series.
    pub orders: usize,
    /// `[sum][terminal of the basis][order]`.
    pub coefficients: Vec<Vec<Vec<u64>>>,
    /// Relations that eliminate a terminal (at `t = 0`).
    pub relations: usize,
    /// Relations that vanish on the basis at `t = 0`: their random combination is
    /// checked to vanish at every order.
    pub checks: usize,
}

/// A relation or a sum as series: `(column, orders)`, sorted by column.
type SeriesRow = Vec<(usize, Vec<u64>)>;

impl TerminalBasis {
    /// [`Self::express`] for truncated series in `t = d - d0` (orders
    /// `0..orders`): sum `m` is `sums[m * orders .. (m + 1) * orders]` (order `k` at
    /// `m * orders + k`), and the relations likewise.
    ///
    /// The elimination is the one of [`Self::express`] at `t = 0` (the relations
    /// that eliminate a terminal, their pivots and the combinations that make them),
    /// factored ONCE; the multipliers `y(t)` of the relations are then lifted order by
    /// order: with `R(t) = sum_j R_j t^j`,
    ///
    /// ```text
    /// w_k = s_k + sum_{j=1..k} R_j^T y_{k-j},   y_k = -E^T w_k[P],   z_k = w_k + R_0^T y_k
    /// ```
    ///
    /// (`E` the combinations at `t = 0`, `P` the pivots), and `z_k` vanishes on every
    /// terminal outside the basis: its entries on the basis are order `k` of the
    /// coefficients. Arithmetic modulo `t^orders` is exact, so every order below
    /// `orders` is exact whatever the degrees of the terminals and relations that are
    /// eliminated; the number of orders is set by the degrees of the coefficients on
    /// the basis alone.
    ///
    /// Checks: the relations that vanish at `t = 0` (the surplus of the null rows) must
    /// vanish at every order on the eliminated basis: a random combination of them is
    /// reduced like a sum and must give zero series (a corrupted relation is an error).
    /// `expected`: the number of relations that eliminate a terminal at a scalar point
    /// of this prime; another number at `d0` means that `d0` is a special point of the
    /// relations, and is refused (as a refused replay).
    pub fn express_series(
        &self,
        prime: u64,
        orders: usize,
        sums: &[Terminals],
        relations: &[Terminals],
        seed: u64,
        expected: Option<usize>,
    ) -> Result<ExpressedSeries, SolverError> {
        if orders == 0
            || !sums.len().is_multiple_of(orders)
            || !relations.len().is_multiple_of(orders)
        {
            return Err(SolverError::InvalidInput(format!(
                "{} sums and {} relations are not series of {orders} orders",
                sums.len(),
                relations.len()
            )));
        }
        let field = Residues(prime);
        // The columns: the other terminals first, then the basis.
        let other: BTreeSet<&Vec<i16>> = sums
            .iter()
            .chain(relations)
            .flat_map(|sum| sum.keys())
            .filter(|terminal| !self.position.contains_key(*terminal))
            .collect();
        let outside = other.len();
        let width = outside + self.kept.len();
        let column: HashMap<&Vec<i16>, usize> = other
            .iter()
            .enumerate()
            .map(|(index, terminal)| (*terminal, index))
            .collect();
        let names: Vec<&Vec<i16>> = other.into_iter().collect();
        let index_of = |terminal: &Vec<i16>| match self.position.get(terminal) {
            Some(index) => outside + index,
            None => column[terminal],
        };
        let gather = |flat: &[Terminals], index: usize| -> SeriesRow {
            let mut row: BTreeMap<usize, Vec<u64>> = BTreeMap::new();
            for (order, terms) in flat[index * orders..(index + 1) * orders]
                .iter()
                .enumerate()
            {
                for (terminal, &value) in terms {
                    let value = value % prime;
                    if value != 0 {
                        row.entry(index_of(terminal))
                            .or_insert_with(|| vec![0; orders])[order] = value;
                    }
                }
            }
            row.into_iter().collect()
        };
        let rows: Vec<SeriesRow> = (0..relations.len() / orders)
            .map(|index| gather(relations, index))
            .collect();
        let targets: Vec<SeriesRow> = (0..sums.len() / orders)
            .map(|index| gather(sums, index))
            .collect();
        // Order 0: the elimination of `express`, with the combination of the relations
        // that makes every pivot row.
        let count = rows.len();
        let mut pivots: Vec<(usize, Vec<u64>, Vec<u64>)> = Vec::new();
        let mut checks: Vec<usize> = Vec::new();
        for (index, relation) in rows.iter().enumerate() {
            let mut row = vec![0u64; width];
            for (column, series) in relation {
                row[*column] = series[0];
            }
            let mut combination = vec![0u64; count];
            combination[index] = 1;
            for (pivot, other, other_combination) in &pivots {
                let factor = row[*pivot];
                if factor != 0 {
                    field.eliminate(&mut row, other, factor);
                    field.eliminate(&mut combination, other_combination, factor);
                }
            }
            let Some(pivot) = row[..outside].iter().position(|&value| value != 0) else {
                if let Some(bad) = row[outside..].iter().position(|&value| value != 0) {
                    // With the count of a scalar point, d0 is a special point.
                    let refused = if expected.is_some() {
                        format!("{REFUSED}: ")
                    } else {
                        String::new()
                    };
                    // Worded without "the basis", which a caller with stored terminals
                    // takes for terminals that do not cover the demand (a scalar point
                    // says so first); here it is a point of the series.
                    return Err(SolverError::Certification(format!(
                        "{refused}relation {index} is a relation among the kept terminals at d0 of the series, for example {:?}",
                        self.kept[bad]
                    )));
                }
                if !relation.is_empty() {
                    checks.push(index);
                }
                continue;
            };
            let scale = inverse(row[pivot], prime);
            for entry in row.iter_mut().chain(combination.iter_mut()) {
                *entry = field.mul(*entry, scale);
            }
            for (_, other, other_combination) in &mut pivots {
                let factor = other[pivot];
                if factor != 0 {
                    field.eliminate(other, &row, factor);
                    field.eliminate(other_combination, &combination, factor);
                }
            }
            pivots.push((pivot, row, combination));
        }
        if let Some(expected) = expected
            && expected != pivots.len()
        {
            return Err(SolverError::Certification(format!(
                "{REFUSED}: {} relations eliminate a terminal at d0, {expected} at a scalar point: a special point",
                pivots.len()
            )));
        }
        // The relations of the pivots, and E restricted to them.
        let used: Vec<usize> = (0..count)
            .filter(|&index| pivots.iter().any(|(_, _, c)| c[index] != 0))
            .collect();
        let combinations: Vec<(usize, Vec<u64>)> = pivots
            .iter()
            .map(|(pivot, _, combination)| {
                (
                    *pivot,
                    used.iter().map(|&index| combination[index]).collect(),
                )
            })
            .collect();
        // The check: a random combination of the relations that vanish at order 0.
        let mut all = targets;
        let sums_count = all.len();
        if !checks.is_empty() {
            let mut random = rand::rngs::StdRng::seed_from_u64(seed ^ 0x6e75_6c6c_6368_6b73);
            let mut check: BTreeMap<usize, Vec<u64>> = BTreeMap::new();
            for &index in &checks {
                let weight = 1 + random.random::<u64>() % (prime - 1);
                for (column, series) in &rows[index] {
                    let entry = check.entry(*column).or_insert_with(|| vec![0; orders]);
                    for (target, &value) in entry.iter_mut().zip(series) {
                        *target = field.add(*target, field.mul(weight, value));
                    }
                }
            }
            all.push(check.into_iter().collect());
        }
        let mut coefficients = Vec::with_capacity(sums_count);
        for (target_index, target) in all.iter().enumerate() {
            let is_check = target_index == sums_count;
            // y per used relation, all orders.
            let mut y: Vec<Vec<u64>> = vec![vec![0u64; orders]; used.len()];
            let mut out: Vec<Vec<u64>> = vec![vec![0u64; orders]; self.kept.len()];
            let mut w = vec![0u64; width];
            for order in 0..orders {
                w.iter_mut().for_each(|value| *value = 0);
                for (column, series) in target {
                    w[*column] = series[order];
                }
                if order > 0 {
                    for (slot, &index) in used.iter().enumerate() {
                        let multipliers = &y[slot][..order];
                        if multipliers.iter().all(|&value| value == 0) {
                            continue;
                        }
                        for (column, series) in &rows[index] {
                            let value = field.convolve(&series[1..=order], multipliers);
                            if value != 0 {
                                w[*column] = field.add(w[*column], value);
                            }
                        }
                    }
                }
                // y_k = -E^T w_k[P].
                for (pivot, combination) in &combinations {
                    let factor = w[*pivot];
                    if factor == 0 {
                        continue;
                    }
                    for (slot, &value) in combination.iter().enumerate() {
                        if value != 0 {
                            y[slot][order] = field.sub(y[slot][order], field.mul(factor, value));
                        }
                    }
                }
                // z_k = w_k + R_0^T y_k.
                for (slot, &index) in used.iter().enumerate() {
                    let multiplier = y[slot][order];
                    if multiplier == 0 {
                        continue;
                    }
                    for (column, series) in &rows[index] {
                        if series[0] != 0 {
                            w[*column] = field.add(w[*column], field.mul(series[0], multiplier));
                        }
                    }
                }
                if let Some(bad) = w[..outside].iter().position(|&value| value != 0) {
                    return Err(SolverError::Certification(if is_check {
                        format!(
                            "the check of {} relations does not vanish at order {order} (on {:?}): a relation is wrong",
                            checks.len(),
                            names[bad]
                        )
                    } else {
                        // Not "the basis" (see the relations above): a series that
                        // order 0 did not show is a wrong series, not other terminals.
                        format!(
                            "sum {target_index} keeps the terminal {:?} at order {order} of its series, which is not a kept terminal",
                            names[bad]
                        )
                    }));
                }
                for (series, &value) in out.iter_mut().zip(&w[outside..]) {
                    series[order] = value;
                }
            }
            if is_check {
                if let Some(bad) = out.iter().position(|series| series.iter().any(|&v| v != 0)) {
                    return Err(SolverError::Certification(format!(
                        "the check of {} relations does not vanish on the kept terminals (on {:?}): a relation is wrong",
                        checks.len(),
                        self.kept[bad]
                    )));
                }
            } else {
                coefficients.push(out);
            }
        }
        Ok(ExpressedSeries {
            orders,
            coefficients,
            relations: pivots.len(),
            checks: checks.len(),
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

    fn add(&self, a: u64, b: u64) -> u64 {
        let sum = a + b;
        if sum >= self.0 { sum - self.0 } else { sum }
    }

    fn sub(&self, a: u64, b: u64) -> u64 {
        if a >= b { a - b } else { a + (self.0 - b) }
    }

    /// `sum_{j=1..k} a[j - 1] * b[k - j]` for residues `a`, `b` of length `k`: the
    /// products are summed in 128 bits and reduced before the sum can overflow.
    fn convolve(&self, a: &[u64], b: &[u64]) -> u64 {
        let modulus = u128::from(self.0);
        let largest = (modulus - 1) * (modulus - 1);
        let batch = (u128::MAX / largest.max(1)).saturating_sub(1).clamp(1, 32) as usize;
        let mut total = 0u128;
        for (step, (&x, &y)) in a.iter().zip(b.iter().rev()).enumerate() {
            total += u128::from(x) * u128::from(y);
            if step % batch == batch - 1 {
                total %= modulus;
            }
        }
        (total % modulus) as u64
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

    /// Relations and sums as series in `t`: `(1 + t) [3] = [1] + t [2]`,
    /// `[4] = (2 + t) [3]`, and `(1 - t)` times the first as a check. The sum
    /// `[3] + t [4] + 5 [1]` is `(6 + t) [1] + (t + t^2) [2]`.
    #[test]
    fn series_are_written_on_the_basis_order_by_order() {
        let orders = 4;
        let basis = TerminalBasis::new(vec![vec![1], vec![2]]).unwrap();
        let series = |orders_of: &[&[(i16, i64)]]| -> Vec<Terminals> {
            (0..orders)
                .map(|order| {
                    orders_of
                        .get(order)
                        .map_or_else(Terminals::new, |terms| sum(terms))
                })
                .collect()
        };
        let first = series(&[&[(3, 1), (1, -1)], &[(3, 1), (2, -1)]]);
        let second = series(&[&[(4, 1), (3, -2)], &[(3, -1)]]);
        let check = series(&[&[(3, 1), (1, -1)], &[(1, 1), (2, -1)], &[(3, -1), (2, 1)]]);
        let relations: Vec<Terminals> = [first, second, check.clone()].concat();
        let sums = series(&[&[(3, 1), (1, 5)], &[(4, 1)]]);
        let out = basis
            .express_series(PRIME, orders, &sums, &relations, 1, Some(2))
            .unwrap();
        assert_eq!(
            out.coefficients,
            vec![vec![vec![6, 1, 0, 0], vec![0, 1, 1, 0]]]
        );
        assert_eq!((out.relations, out.checks), (2, 1));
        // The scalar elimination at t = 0 agrees with order 0.
        let scalar = basis
            .express(
                PRIME,
                &sums[..1],
                &[
                    relations[0].clone(),
                    relations[orders].clone(),
                    relations[2 * orders].clone(),
                ],
            )
            .unwrap();
        assert_eq!(scalar.coefficients, vec![vec![6, 0]]);
        // A wrong order of the check is seen.
        let mut wrong = relations.clone();
        wrong[2 * orders + 2] = sum(&[(3, -1), (2, 2)]);
        let error = basis
            .express_series(PRIME, orders, &sums, &wrong, 1, Some(2))
            .unwrap_err();
        assert!(error.to_string().contains("a relation is wrong"), "{error}");
        // Another number of relations than at a scalar point: a special point.
        let error = basis
            .express_series(PRIME, orders, &sums, &relations, 1, Some(3))
            .unwrap_err();
        assert!(error.to_string().contains(REFUSED), "{error}");
        // At t = 0 the first relation degenerates to one among the basis: refused
        // with the scalar count, an error without it.
        let degenerate: Vec<Terminals> = [
            series(&[&[(1, -1), (2, 1)], &[(3, 1)]]),
            relations[orders..2 * orders].to_vec(),
        ]
        .concat();
        let error = basis
            .express_series(PRIME, orders, &sums, &degenerate, 1, Some(2))
            .unwrap_err();
        assert!(error.to_string().contains(REFUSED), "{error}");
        let error = basis
            .express_series(PRIME, orders, &sums, &degenerate, 1, None)
            .unwrap_err();
        assert!(!error.to_string().contains(REFUSED), "{error}");
        // Series of other lengths.
        assert!(
            basis
                .express_series(PRIME, orders, &sums[..3], &relations, 1, None)
                .is_err()
        );
    }
}
