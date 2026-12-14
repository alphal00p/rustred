//! sym-5a9c-b4b5 Options B4 and B5 (`RUSTRED_SAMPLED_FACTOR_REST`, the
//! sampled replay with T3 only): the numerator lifts of Symbolica community
//! 5a9c11487 (`lifting/numerator.rs`: `reuse_denominator` and `Taylor`) in
//! RustRed's lift.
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
//! B5, a Taylor-shifted dense numerator: once the denominator is known (the
//! lifted `g = f K_int` of B3 is a polynomial, or `f` is one), a dense
//! numerator `N(x) = x^power M(x)` with `16 <= deg M <= 512` may have far
//! shorter coefficients in powers of `x - c` for a small center `c` (the root
//! mean `-a_{m-1} / (m a_m)` when it is small, or one of `-6..=6`). At every
//! image the lift shifts the CRT residues of `M` (a change of basis only: the
//! CRT and the samples stay in `x`), keeps the low and the high runs of
//! shifted coefficients that guess within the margin (B4's scaled guess, else
//! maximal-quotient reconstruction) and hands the source this [`Taylor`] form
//! when its unknown middle interval is shorter than the unfrozen values of
//! ordinary freezing: the source then interpolates only the middle at the
//! next prime (Newton, at most that many nodes) and checks the whole
//! numerator at the check points; a form without unknowns gives the lift's
//! candidate. A refuted form falls back to S1's Newton on all the prime's
//! points and the output gets no form again; a lift whose candidate a
//! verification prime refutes computes no form again.
//!
//! [`GUESS_MARGIN_BITS`]: super::lift::GUESS_MARGIN_BITS
use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
use symbolica::domains::{Field, Ring, RingOps};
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

/// B5: a Taylor form of a dense numerator `N(x) = x^power M(x)` (`deg M =
/// m`, every coefficient of `M` nonzero): `M(x) = sum_k b_k (x - c)^k` with
/// the low run `b_0 .. b_{start - 1}` and the high run `b_end .. b_m` known
/// and the middle `start .. end` unknown (`known` holds zero there).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Taylor {
    pub center: i64,
    pub power: usize,
    pub known: Vec<Rational>,
    pub start: usize,
    pub end: usize,
}

/// The degrees of `M` worth a Taylor form (Symbolica's bounds: a shorter one
/// is left to ordinary freezing, a longer one would cost quadratic work).
const TAYLOR_DEGREES: std::ops::RangeInclusive<usize> = 16..=512;

/// The fixed shift centers tried besides the root mean.
const TAYLOR_CENTERS: std::ops::RangeInclusive<i64> = -6..=6;

/// Largest `|c|` of a root mean used as a center.
const TAYLOR_MEAN_BOUND: u64 = 64;

/// `P(t + c)` from `P` (ascending coefficients), in place (Ruffini-Horner).
fn shift(coefficients: &mut [Integer], c: &Integer) {
    let n = coefficients.len();
    for i in 0..n.saturating_sub(1) {
        for j in (i..n - 1).rev() {
            let carry = &coefficients[j + 1] * c;
            coefficients[j] += carry;
        }
    }
}

/// `P(x)` at the integer `c` (Horner).
fn evaluate(coefficients: &[Integer], c: &Integer) -> Integer {
    let mut value = Integer::zero();
    for coefficient in coefficients.iter().rev() {
        value = &(&value * c) + coefficient;
    }
    value
}

impl Taylor {
    /// The unknown middle coefficients.
    pub(super) fn unknowns(&self) -> usize {
        self.end - self.start
    }

    /// The shift cancelling the next-to-leading coefficient of `M` modulo the
    /// prime of the image, `-a_{m-1} / (m a_m)`, when it has a small
    /// representative (for a power of a linear factor it is the root).
    fn root_mean(image: &[u64], prime: u64, m: usize) -> Option<i64> {
        let f = Zp64::new(prime);
        let n = image.len().checked_sub(1)?;
        let lead = f.mul(&f.to_element(m as u64 % prime), &f.to_element(image[n] % prime));
        if f.is_zero(&lead) {
            return None;
        }
        let next = f.to_element(image[n - 1] % prime);
        let value = f.from_element(&f.div(&f.neg(&next), &lead));
        if value <= TAYLOR_MEAN_BOUND {
            Some(value as i64)
        } else if prime - value <= TAYLOR_MEAN_BOUND {
            Some(-((prime - value) as i64))
        } else {
            None
        }
    }

    /// The Taylor form of the numerator values `residues` (ascending, CRT
    /// residues modulo `modulus`; `image` the numerator of the last image,
    /// modulo `prime`) when it leaves fewer than `budget` unknowns (the
    /// unfrozen values of ordinary freezing), Symbolica 5a9c11487's
    /// `Taylor::predict`: of the root mean and the centers `-6..=6`, the one
    /// whose value `M(c)` has the smallest guess (a nonzero center; no oracle
    /// value at it is needed, so it may be a pole), then the longest low and
    /// high runs of guessed shifted coefficients. A guess is the scaled value
    /// of [`scaled`] with the common denominator of the frozen values (grown
    /// by the denominators of the low run), else a maximal-quotient
    /// reconstruction within the margin. `mutate` (test hook): the constant
    /// `b_0` moved by one.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn predict(
        residues: &[Integer],
        image: &[u64],
        prime: u64,
        frozen: &[Option<Rational>],
        modulus: &Integer,
        bound: &Integer,
        budget: usize,
        mutate: bool,
    ) -> Option<Self> {
        if budget == 0 || image.len() != residues.len() {
            return None;
        }
        let power = residues.iter().position(|r| !r.is_zero())?;
        let m = residues.len() - 1 - power;
        if !TAYLOR_DEGREES.contains(&m) || residues[power..].iter().any(Integer::is_zero) {
            return None;
        }
        let poly = &residues[power..];
        let mut scale = common_denominator(frozen, modulus);
        let guess = |value: &Integer, scale: &Integer| -> Option<(Integer, Rational)> {
            if let Some(q) = scaled(value, scale, modulus, bound) {
                return Some((q.numerator_ref().abs() * q.denominator_ref(), q));
            }
            let residue = value % modulus;
            let q = Rational::maximal_quotient_reconstruction(&residue, modulus, None).ok()?;
            let height = q.numerator_ref().abs() * q.denominator_ref();
            (&height < bound).then_some((height, q))
        };
        let mean = Self::root_mean(image, prime, m);
        let (_, center, constant) = mean
            .into_iter()
            .chain(TAYLOR_CENTERS.filter(|&c| Some(c) != mean))
            .filter_map(|c| guess(&evaluate(poly, &Integer::from(c)), &scale).map(|(height, q)| (height, c, q)))
            .min_by(|a, b| a.0.cmp(&b.0))?;
        if center == 0 {
            return None;
        }
        let mut shifted = poly.to_vec();
        shift(&mut shifted, &Integer::from(center));
        let mut known = vec![Rational::zero(); m + 1];
        scale = scale.lcm(constant.denominator_ref());
        known[0] = constant;
        let mut start = 1;
        let mut end = m + 1;
        for c in &shifted[1..] {
            let Some((_, q)) = guess(c, &scale) else {
                break;
            };
            if !q.denominator_ref().is_one() && scale < *modulus {
                scale = scale.lcm(q.denominator_ref());
            }
            known[start] = q;
            start += 1;
        }
        while end > start {
            let Some((_, q)) = guess(&shifted[end - 1], &scale) else {
                break;
            };
            end -= 1;
            known[end] = q;
        }
        if mutate {
            known[0] = &known[0] + &Rational::one();
        }
        (end - start < budget).then_some(Self {
            center,
            power,
            known,
            start,
            end,
        })
    }

    /// The numerator's coefficients (ascending, degree `power + m`) when
    /// every shifted one is known; `None` otherwise or for a zero leading
    /// coefficient.
    pub(super) fn expand(&self) -> Option<Vec<Rational>> {
        if self.unknowns() != 0 {
            return None;
        }
        let mut lcm = Integer::one();
        for q in &self.known {
            lcm = lcm.lcm(q.denominator_ref());
        }
        let mut integral: Vec<Integer> = self
            .known
            .iter()
            .map(|q| q.numerator_ref() * &lcm.quot_rem(q.denominator_ref()).0)
            .collect();
        shift(&mut integral, &Integer::from(-self.center));
        if integral.last()?.is_zero() {
            return None;
        }
        let mut values = vec![Rational::zero(); self.power];
        values.extend(integral.into_iter().map(|n| Rational::from((n, lcm.clone()))));
        Some(values)
    }

    /// The same form for the numerator times `factor` (B3: back to `f`'s
    /// normalization).
    pub(super) fn times(&self, factor: &Rational) -> Self {
        Self {
            known: self.known.iter().map(|q| q * factor).collect(),
            ..self.clone()
        }
    }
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

    /// `sum_k b_k (x - c)^k` in ascending monomial coefficients.
    fn from_taylor(b: &[Integer], c: i64) -> Vec<Integer> {
        let mut a = b.to_vec();
        shift(&mut a, &Integer::from(-c));
        a
    }

    /// The residues (symmetric) of `x^power M` modulo `modulus` and its image
    /// modulo `prime`.
    fn lifted(monomials: &[Integer], power: usize, modulus: &Integer, prime: u64) -> (Vec<Integer>, Vec<u64>) {
        let mut values = vec![Integer::zero(); power];
        values.extend(monomials.iter().cloned());
        let f = Zp64::new(prime);
        let image = values.iter().map(|v| f.from_element(&super::super::field::reduce(&f, v))).collect();
        (values.iter().map(|v| v.clone().symmetric_mod(modulus)).collect(), image)
    }

    /// B5: a dense numerator with short Taylor coefficients around 3 except a
    /// long middle gets the form with both runs exact and only the middle
    /// unknown (the fixed centers: its root mean is no small integer); a form
    /// without unknowns expands to the numerator; `mutate` moves the
    /// constant; short monomial coefficients (center 0 best), a zero
    /// coefficient, a degree below 16 or a budget the middle does not beat
    /// give none.
    #[test]
    fn b5_a_taylor_form_keeps_the_short_runs_and_leaves_the_middle() {
        let primes = ["4611686018427387847", "4611686018427388039", "4611686018427388073"];
        let modulus = big(primes[0]) * big(primes[1]) * big(primes[2]);
        let prime: u64 = primes[2].parse().unwrap();
        let bound = margin_bound(&modulus, GUESS_MARGIN_BITS);
        // 3^107 (a power of two would not do: 2^170 + c modulo these primes
        // has a partial quotient of 2^39 > 2^32, so maximal-quotient
        // reconstruction finds a wrong rational within the margin)
        let h = big("1127130637840908780976740490797413723399509150616187");
        let b: Vec<Integer> = (0..=20i64)
            .map(|k| {
                if (6..=14).contains(&k) {
                    &h + &Integer::from(1000 + k)
                } else {
                    Integer::from(k + 1)
                }
            })
            .collect();
        let monomials = from_taylor(&b, 3);
        assert!(monomials.iter().all(|a| !a.is_zero()));
        let (residues, image) = lifted(&monomials, 2, &modulus, prime);
        let frozen = vec![None; residues.len()];
        let form = Taylor::predict(&residues, &image, prime, &frozen, &modulus, &bound, 23, false)
            .expect("a Taylor form");
        assert_eq!((form.center, form.power, form.start, form.end), (3, 2, 6, 15));
        assert_eq!(form.unknowns(), 9);
        for k in (0..6).chain(15..=20) {
            assert_eq!(form.known[k], Rational::from(b[k].clone()), "b_{k}");
        }
        assert!(form.expand().is_none());
        // the middle must beat the budget
        assert!(Taylor::predict(&residues, &image, prime, &frozen, &modulus, &bound, 9, false).is_none());
        assert!(Taylor::predict(&residues, &image, prime, &frozen, &modulus, &bound, 0, false).is_none());
        // no unknowns: the expansion is the numerator
        let small: Vec<Integer> = (0..=20i64).map(|k| Integer::from(k % 7 + 1)).collect();
        let monomials = from_taylor(&small, -5);
        let (residues, image) = lifted(&monomials, 1, &modulus, prime);
        let frozen = vec![None; residues.len()];
        let form = Taylor::predict(&residues, &image, prime, &frozen, &modulus, &bound, 22, false).unwrap();
        assert_eq!((form.center, form.power, form.unknowns()), (-5, 1, 0));
        let mut expected = vec![Rational::zero()];
        expected.extend(monomials.iter().cloned().map(Rational::from));
        assert_eq!(form.expand(), Some(expected.clone()));
        let half = Rational::from((Integer::one(), Integer::from(2)));
        let halved: Vec<Rational> = expected.iter().map(|q| q * &half).collect();
        assert_eq!(form.times(&half).expand(), Some(halved));
        // mutate: the constant moved by one
        let mutated = Taylor::predict(&residues, &image, prime, &frozen, &modulus, &bound, 22, true).unwrap();
        assert_eq!(mutated.known[0], &form.known[0] + &Rational::one());
        assert_ne!(mutated.expand(), Some(expected));
        // short monomial coefficients: center 0 is best, no form
        let plain: Vec<Integer> = (0..=20i64).map(|k| Integer::from(k + 1)).collect();
        let (residues, image) = lifted(&plain, 0, &modulus, prime);
        assert!(Taylor::predict(&residues, &image, prime, &frozen[1..], &modulus, &bound, 21, false).is_none());
        // a zero coefficient (not dense), or a degree below 16: none
        let mut sparse = monomials.clone();
        sparse[4] = Integer::zero();
        let (residues, image) = lifted(&sparse, 1, &modulus, prime);
        assert!(Taylor::predict(&residues, &image, prime, &frozen, &modulus, &bound, 22, false).is_none());
        let short = from_taylor(&small[..15], -5);
        let (residues, image) = lifted(&short, 1, &modulus, prime);
        assert!(Taylor::predict(&residues, &image, prime, &frozen[..16], &modulus, &bound, 16, false).is_none());
    }
}
