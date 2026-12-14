//! sym-5a9c-b4b5 Option B4 (`RUSTRED_SAMPLED_FACTOR_REST`, the sampled
//! replay with T3 only): the numerator lift of Symbolica community 5a9c11487
//! (`lifting/numerator.rs`, `reuse_denominator`) in RustRed's lift.
//!
//! B4, a frozen scalar denominator: the numerator values of a lifted
//! function share a scalar denominator. With B3's `g = f K_int` and a fully
//! known denominator, `g = P / c` for `f = P / Q` over Z and `c` the content
//! of `Q`; without B3 the monic normalization `N = P / lc(Q)`. Once frozen
//! values reveal it, `L` the lcm of their denominators, an unfrozen value
//! with residue `r` modulo the CRT modulus `M` is accepted as `s / L`, `s`
//! the symmetric representative of `r L mod M`, when `|s| < M / 2^32` (the
//! lift's margin, [`GUESS_MARGIN_BITS`]): it needs about `log|s|` bits
//! instead of maximal-quotient reconstruction's `log|num| + log den + 32`.
//! A common denominator of the frozen values also clears every integral
//! combination of them; the lcm stops (no reuse) before unrelated
//! denominators reach the modulus.
//!
//! Every accepted value is a frozen hypothesis like the others (see
//! [`super::lift::Frozen`]): the source checks every image it builds from
//! it at fresh points, the lift's candidates are confirmed by further
//! primes and verified at fresh ones, and a lift whose candidate a
//! verification prime refutes uses no reused value again.
//!
//! [`GUESS_MARGIN_BITS`]: super::lift::GUESS_MARGIN_BITS
use symbolica::prelude::{Integer, Rational};

/// The lcm of the denominators of the frozen values; one when none is
/// fractional, when the lcm reaches the modulus, or when it is not
/// invertible modulo it (a prime of the modulus divides a denominator).
pub(super) fn common_denominator(frozen: &[Option<Rational>], modulus: &Integer) -> Integer {
    let mut scale = Integer::one();
    for q in frozen.iter().flatten() {
        if !q.denominator_ref().is_one() && *q.denominator_ref() != scale {
            scale = scale.lcm(q.denominator_ref());
            if scale >= *modulus {
                return Integer::one();
            }
        }
    }
    if !scale.gcd(modulus).is_one() {
        return Integer::one();
    }
    scale
}

/// `s / b`, `s` the symmetric representative of `r b mod modulus`, when
/// `|s| < bound`: if `b` clears the value, `s` is its numerator times `b /
/// den`.
pub(super) fn scaled(r: &Integer, b: &Integer, modulus: &Integer, bound: &Integer) -> Option<Rational> {
    let n = (r * b).symmetric_mod(modulus);
    (n.abs() < *bound).then(|| Rational::from((n, b.clone())))
}

/// Freeze every unfrozen value (`frozen[i]` `None`) that [`scaled`] accepts
/// with the common denominator of the frozen ones, as its guess too; the
/// number of values frozen so. `mutate` (test hook): every accepted value
/// is moved by one, a wrong hypothesis that the source's check points and
/// the lift's verification primes must refute.
pub(super) fn reuse_denominator(
    residues: &[Integer],
    frozen: &mut [Option<Rational>],
    guesses: &mut [Option<Rational>],
    modulus: &Integer,
    bound: &Integer,
    mutate: bool,
) -> usize {
    let scale = common_denominator(frozen, modulus);
    if scale.is_one() {
        return 0;
    }
    let mut count = 0;
    for ((r, known), guess) in residues.iter().zip(frozen.iter_mut()).zip(guesses.iter_mut()) {
        if known.is_none()
            && let Some(mut q) = scaled(r, &scale, modulus, bound)
        {
            if mutate {
                q = &q + &Rational::one();
            }
            *known = Some(q.clone());
            *guess = Some(q);
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reduction::ordered_reduction::modular::lift::{GUESS_MARGIN_BITS, margin_bound};

    /// The CRT residue (symmetric) of `q` modulo `modulus` (`q`'s
    /// denominator coprime to it).
    fn residue(q: &Rational, modulus: &Integer) -> Integer {
        let inverse = q.denominator_ref().mod_inverse(modulus);
        (q.numerator_ref() * &inverse).symmetric_mod(modulus)
    }

    fn big(text: &str) -> Integer {
        text.parse().unwrap()
    }

    /// B4: with one small value frozen, the large values sharing its scalar
    /// denominator are accepted (and exact) where maximal-quotient
    /// reconstruction within the margin still refuses them; values whose
    /// denominator the lcm does not clear stay unfrozen; no frozen
    /// denominator, or one reaching the modulus, accepts nothing; `mutate`
    /// moves every accepted value by one.
    #[test]
    fn b4_a_frozen_scalar_denominator_lifts_the_large_values_early() {
        // M ~ 2^186 (three 62-bit primes): margin bound ~ 2^154.
        let modulus = big("4611686018427387847")
            * big("4611686018427388039")
            * big("4611686018427388073");
        let bound = margin_bound(&modulus, GUESS_MARGIN_BITS);
        let c = big("1267650600228229401496703205653"); // ~2^100, odd
        let a = big("98765432109876543210987654321098765"); // ~2^116
        let values = [
            Rational::from((Integer::from(3), c.clone())),
            Rational::from((a.clone(), c.clone())),
            Rational::from((-a.clone() + Integer::from(17), c.clone())),
            // not cleared by c: unrelated denominator
            Rational::from((a.clone(), big("1000000000000000000000000000057"))),
        ];
        let residues: Vec<Integer> = values.iter().map(|q| residue(q, &modulus)).collect();
        let reconstruct = |r: &Integer| Rational::maximal_quotient_reconstruction(r, &modulus, None).ok();
        // maximal quotient within the margin: |a| c ~ 2^216 > bound
        for (r, q) in residues.iter().zip(&values).skip(1) {
            let height = |g: &Rational| g.numerator_ref().abs() * g.denominator_ref();
            assert!(reconstruct(r).is_none_or(|g| height(&g) >= bound || &g != q));
        }
        let mut frozen = vec![Some(values[0].clone()), None, None, None];
        let mut guesses = vec![Some(values[0].clone()), None, None, None];
        let count = reuse_denominator(&residues, &mut frozen, &mut guesses, &modulus, &bound, false);
        assert_eq!(count, 2);
        assert_eq!(frozen[1].as_ref(), Some(&values[1]));
        assert_eq!(frozen[2].as_ref(), Some(&values[2]));
        assert_eq!(guesses[1], frozen[1]);
        assert!(frozen[3].is_none() && guesses[3].is_none());
        // mutate: accepted values moved by one
        let mut frozen = vec![Some(values[0].clone()), None, None, None];
        let mut guesses = frozen.clone();
        let count = reuse_denominator(&residues, &mut frozen, &mut guesses, &modulus, &bound, true);
        assert_eq!(count, 2);
        assert_eq!(frozen[1].as_ref(), Some(&(&values[1] + &Rational::one())));
        // integral frozen values: no scalar denominator
        let mut frozen = vec![Some(Rational::from(5)), None, None, None];
        let mut guesses = frozen.clone();
        assert_eq!(reuse_denominator(&residues, &mut frozen, &mut guesses, &modulus, &bound, false), 0);
        assert!(frozen[1].is_none());
        // an lcm reaching the modulus, or not invertible modulo it: none
        let huge = Rational::from((Integer::one(), &modulus + &Integer::from(2)));
        assert!(common_denominator(&[Some(huge)], &modulus).is_one());
        let shared = Rational::from((Integer::one(), big("4611686018427388039") * Integer::from(3)));
        assert!(common_denominator(&[Some(shared)], &modulus).is_one());
        let divisor = Rational::from((Integer::one(), big("4611686018427388039")));
        let mut frozen = vec![Some(divisor), None, None, None];
        let mut guesses = frozen.clone();
        assert_eq!(reuse_denominator(&residues, &mut frozen, &mut guesses, &modulus, &bound, false), 0);
    }
}
