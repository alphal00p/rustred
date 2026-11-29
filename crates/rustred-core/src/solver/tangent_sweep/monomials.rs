//! Monomials of one degree in the family coordinates.

use std::collections::HashMap;

use super::super::SolverError;

/// Coordinates at most: the denominators and the homogenising coordinate.
pub(crate) const MAX_VARIABLES: usize = 24;
/// Degrees at most (5 bits per exponent in [`key`]).
const MAX_DEGREE: usize = 31;

pub(crate) type Exponents = [u8; MAX_VARIABLES];

fn key(exponents: &Exponents) -> u128 {
    exponents.iter().enumerate().fold(0, |key, (variable, &e)| {
        key | u128::from(e) << (5 * variable)
    })
}

/// All monomials of one degree, in lexicographic order of their sorted
/// variable tuples.
pub(crate) struct Monomials {
    list: Vec<Exponents>,
    index: HashMap<u128, u32>,
}

impl Monomials {
    pub(crate) fn new(variables: usize, degree: usize) -> Result<Self, SolverError> {
        if variables > MAX_VARIABLES || degree > MAX_DEGREE {
            return Err(SolverError::InvalidInput(format!(
                "degree {degree} in {variables} coordinates exceeds the monomial tables"
            )));
        }
        fn fill(
            list: &mut Vec<Exponents>,
            current: &mut Exponents,
            first: usize,
            variables: usize,
            left: usize,
        ) {
            if left == 0 {
                list.push(*current);
                return;
            }
            for variable in first..variables {
                current[variable] += 1;
                fill(list, current, variable, variables, left - 1);
                current[variable] -= 1;
            }
        }
        let mut list = Vec::new();
        fill(&mut list, &mut [0; MAX_VARIABLES], 0, variables, degree);
        let index = list
            .iter()
            .enumerate()
            .map(|(position, exponents)| (key(exponents), position as u32))
            .collect();
        Ok(Self { list, index })
    }

    pub(crate) fn len(&self) -> usize {
        self.list.len()
    }

    pub(crate) fn list(&self) -> &[Exponents] {
        &self.list
    }

    /// The position of a monomial of this degree.
    pub(crate) fn position(&self, exponents: &Exponents) -> Option<usize> {
        self.index.get(&key(exponents)).map(|&p| p as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monomials_are_complete_distinct_and_found_again() {
        // 21 coordinates: C(22, 2) and C(23, 3) monomials.
        for (variables, degree, count) in [(21, 2, 231), (21, 3, 1771), (3, 0, 1), (1, 5, 1)] {
            let monomials = Monomials::new(variables, degree).unwrap();
            assert_eq!(monomials.len(), count);
            for (position, exponents) in monomials.list().iter().enumerate() {
                assert_eq!(exponents.iter().map(|&e| e as usize).sum::<usize>(), degree);
                assert_eq!(monomials.position(exponents), Some(position));
            }
        }
        assert!(Monomials::new(25, 2).is_err());
        assert!(Monomials::new(3, 32).is_err());
    }
}
