//! T6 batch 2: the null rows of a series sweep ([`super::super::SweepOptions::series`]).
//!
//! A null right-hand side is a random combination `sum_j r_j row_j(d)` of relations
//! of the box, with weights `r_j` and relations `(field, seed)` drawn independently
//! of the point. Every row is of degree one in `d` (`row(d0 + t) = row(d0) + t row'`,
//! [`super::super::rows::Templates::dimension_rows`]), so the series of a null row in
//! `t = d - d0` has exactly two orders: order 0 is the scalar null row at `d0` (drawn by
//! [`LearnedSector::random_relation`] itself, with the same random numbers), order 1 is
//! `sum_j r_j row'_j`, and every higher order is zero.

use std::collections::BTreeMap;

use rand::Rng;

use super::super::rows::Rows;
use super::{
    LearnedSector, Multiplier, Seed, WeightedIntegral, bx_powers, internal, pack, powers_i16,
    unpack,
};
use crate::solver::SolverError;

impl LearnedSector {
    /// The seed that [`Self::random_relation`] draws with these random numbers (the
    /// same calls in the same order).
    fn random_seed(&self, random: &mut impl Rng, degree: usize, largest: &[i16]) -> (u32, Seed) {
        let field = random.random_range(0..self.rows.fields.len() as u32);
        let degree = match self.columns.numerators {
            0 => 0,
            _ => random.random_range(0..=degree.min(self.bx.rank() - self.rows.degree)),
        };
        let states: Vec<usize> = (0..self.bx.state_count())
            .filter(|&state| {
                self.bx
                    .dotted()
                    .iter()
                    .zip(self.bx.state(state))
                    .all(|(&line, &power)| i16::from(power) <= largest[line].max(1))
            })
            .collect();
        let seed = Seed {
            degree,
            state: states[random.random_range(0..states.len())],
            monomial: random.random_range(0..self.columns.monomials[degree].len()),
        };
        (field, seed)
    }

    /// One random relation of the box as a truncated series in `t = d - d0`: order 0
    /// (exactly [`Self::random_relation`] at the sector's point, with the same random
    /// numbers) and order 1 (the dimension parts `rows1` of the same relation: its
    /// in-sector terms and its pinched ones), with the relation for the record.
    pub(in super::super) fn random_relation_series<R: Rng + Clone>(
        &self,
        random: &mut R,
        degree: usize,
        largest: &[i16],
        rows1: &Rows,
    ) -> Result<(Vec<WeightedIntegral>, Vec<WeightedIntegral>, Multiplier), SolverError> {
        let (field, seed) = self.random_seed(&mut random.clone(), degree, largest);
        let (order0, multiplier) = self.random_relation(random, degree, largest);
        let powers = powers_i16(
            &bx_powers(&self.bx, seed.state, self.monomial(seed)),
            self.bx.slots(),
        );
        if multiplier.field != field || multiplier.seed != powers {
            return Err(internal(
                "the series null row drew another relation than the scalar one",
            ));
        }
        let arith = &self.arith;
        let row = rows1
            .fields
            .get(field as usize)
            .ok_or_else(|| internal("the dimension rows are of another sector"))?;
        let mut terms: BTreeMap<u128, super::Fe> = BTreeMap::new();
        let mut columns = Vec::new();
        self.shift_columns(seed, false, &mut columns);
        for &(shift, value) in &row.constant {
            let column = columns[shift as usize];
            if column >= 0 {
                let key = pack(&self.columns.powers[column as usize]);
                let entry = terms.entry(key).or_insert(arith.zero());
                *entry = arith.add(*entry, value);
            }
        }
        // The pinched terms, as `visit_pinched` (the pinches are those of the rows at the
        // point; the dimension part has no factor of a power or an exponent).
        let state = self.bx.state(seed.state);
        let seed_key = pack(&bx_powers(&self.bx, seed.state, self.monomial(seed)));
        for &(pinch, coefficient) in &row.pinch_constant {
            let pinch = &self.rows.pinches[pinch as usize];
            let mut pinched = pinch.pinched != 0;
            let mut dead = false;
            for (position, (&dots, &power)) in pinch.dots.iter().zip(state).enumerate() {
                if dots >= power {
                    pinched = true;
                    dead |= self.rows.cut_dotted[position];
                }
            }
            if !pinched || dead {
                continue;
            }
            let entry = terms
                .entry(seed_key.wrapping_sub(pinch.delta))
                .or_insert(arith.zero());
            *entry = arith.add(*entry, arith.mul(self.small[1], coefficient));
        }
        let order1 = terms
            .into_iter()
            .filter(|(_, value)| !arith.is_zero(*value))
            .map(|(key, value)| {
                (
                    powers_i16(&unpack(key), self.bx.slots()),
                    arith.to_u64(value),
                )
            })
            .collect();
        Ok((order0, order1, multiplier))
    }
}
