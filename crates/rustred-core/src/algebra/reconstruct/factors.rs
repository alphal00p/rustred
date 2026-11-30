//! Linear factors with small rational roots of a denominator.
//!
//! Denominators of reductions are, up to a small rest, products of linear
//! factors `x - a/b` with small `a` and `b`. One prime is enough to find them:
//! a false root among the candidates has a probability of the number of
//! candidates times the degree over the prime. Once they are known, later
//! primes fit the function times these factors, which has a denominator of a
//! much lower degree.

use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
use symbolica::domains::{Field, RingOps};
use symbolica::prelude::Ring;

use super::Zp;
use super::poly::{horner, trim};

/// Largest numerator and denominator of a root.
const MAX_ROOT_NUMERATOR: i64 = 256;
const MAX_ROOT_DENOMINATOR: i64 = 32;

/// A root `numerator / denominator` of some multiplicity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SmallRoot {
    pub numerator: i64,
    pub denominator: i64,
    pub multiplicity: usize,
}

impl SmallRoot {
    /// The root modulo the field's prime (larger than any candidate).
    fn image(&self, field: &Zp64) -> Zp {
        image(field, self.numerator, self.denominator)
    }
}

fn image(field: &Zp64, numerator: i64, denominator: i64) -> Zp {
    let top = field.to_element(numerator.unsigned_abs());
    let top = if numerator < 0 { field.neg(&top) } else { top };
    field.div(&top, &field.to_element(denominator.unsigned_abs()))
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// The roots `a / b` with small `a` and `b`, with their multiplicities.
pub fn small_roots(field: &Zp64, polynomial: &[Zp]) -> Vec<SmallRoot> {
    let mut rest = polynomial.to_vec();
    trim(field, &mut rest);
    let mut roots = Vec::new();
    for denominator in 1..=MAX_ROOT_DENOMINATOR {
        for numerator in -MAX_ROOT_NUMERATOR..=MAX_ROOT_NUMERATOR {
            if gcd(numerator.unsigned_abs(), denominator.unsigned_abs()) != 1 {
                continue;
            }
            let root = image(field, numerator, denominator);
            let mut multiplicity = 0;
            while rest.len() > 1 && field.is_zero(&horner(field, &rest, &root)) {
                rest = deflate(field, &rest, &root);
                multiplicity += 1;
            }
            if multiplicity > 0 {
                roots.push(SmallRoot {
                    numerator,
                    denominator,
                    multiplicity,
                });
            }
            if rest.len() == 1 {
                return roots;
            }
        }
    }
    roots
}

/// The quotient by `x - root`.
fn deflate(field: &Zp64, polynomial: &[Zp], root: &Zp) -> Vec<Zp> {
    let mut quotient = vec![field.zero(); polynomial.len() - 1];
    let mut carry = field.zero();
    for (index, coefficient) in polynomial.iter().enumerate().skip(1).rev() {
        carry = field.add(&field.mul(&carry, root), coefficient);
        quotient[index - 1] = carry;
    }
    quotient
}

/// The degree of the product of the factors.
pub fn degree(roots: &[SmallRoot]) -> usize {
    roots.iter().map(|root| root.multiplicity).sum()
}

/// The product of the factors `x - root` at a point.
pub fn product_at(field: &Zp64, roots: &[SmallRoot], x: &Zp) -> Zp {
    let mut product = field.one();
    for root in roots {
        let factor = field.sub(x, &root.image(field));
        for _ in 0..root.multiplicity {
            product = field.mul(&product, &factor);
        }
    }
    product
}

/// A polynomial times the factors `x - root`.
pub fn times_factors(field: &Zp64, polynomial: &[Zp], roots: &[SmallRoot]) -> Vec<Zp> {
    let mut product = polynomial.to_vec();
    for root in roots {
        let value = root.image(field);
        for _ in 0..root.multiplicity {
            let mut next = vec![field.zero(); product.len() + 1];
            for (index, coefficient) in product.iter().enumerate() {
                next[index + 1] = field.add(&next[index + 1], coefficient);
                next[index] = field.sub(&next[index], &field.mul(coefficient, &value));
            }
            product = next;
        }
    }
    product
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_roots_are_found_and_divided_out() {
        let field = Zp64::new((1 << 61) - 1);
        let rest: Vec<Zp> = [7u64, 0, 3, 1_000_003, 5]
            .iter()
            .map(|&v| field.to_element(v))
            .collect();
        let roots = [(0, 1, 2), (4, 1, 3), (14, 3, 1), (-5, 2, 2), (11, 2, 1)].map(
            |(numerator, denominator, multiplicity)| SmallRoot {
                numerator,
                denominator,
                multiplicity,
            },
        );
        let product = times_factors(&field, &rest, &roots);
        assert_eq!(product.len(), rest.len() + 9);
        let mut found = small_roots(&field, &product);
        found.sort_by_key(|root| (root.denominator, root.numerator));
        let mut expected = roots.to_vec();
        expected.sort_by_key(|root| (root.denominator, root.numerator));
        assert_eq!(found, expected);
        assert_eq!(degree(&found), 9);
        let x = field.to_element(123_456_789);
        let value = field.mul(&horner(&field, &rest, &x), &product_at(&field, &found, &x));
        assert_eq!(value, horner(&field, &product, &x));
        assert!(small_roots(&field, &rest).is_empty());
    }
}
