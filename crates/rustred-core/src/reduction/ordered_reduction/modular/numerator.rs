//! sym-5a9c-b4b5 Options B4 and B5 (`RUSTRED_SAMPLED_FACTOR_REST`, the
//! sampled replay with T3 only): the numerator lifts of Symbolica community
//! 5a9c11487 (`lifting/numerator.rs`: `reuse_denominator` and `Taylor`, with
//! 7c2d58a22's mixed Newton centers, `Expansion`) in RustRed's lift.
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
//! maximal-quotient reconstruction); when that leaves unknowns, the low run
//! may instead be Newton steps at up to four small centers (7c2d58a22: each
//! step divides by `x - c` for the center whose value has the smallest guess,
//! the rest is read in powers of `x - c` from the high end). The lift hands
//! the source this [`Taylor`] form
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

/// B5: a Newton expansion of a dense numerator `N(x) = x^power M(x)` (`deg M
/// = m`, every coefficient of `M` nonzero), Symbolica 7c2d58a22's
/// `Expansion`: `M(x) = a_0 + (x - c_0) (a_1 + (x - c_1) (a_2 + ...))` with
/// the steps `(c_k, a_k)`. The first `low` steps are known, at centers chosen
/// step by step (5a9c11487's Taylor form: all at `center`); the others are at
/// `center` (the Taylor coefficients of the quotient left), the `unknowns`
/// after the low ones unknown (zero here), the rest known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Taylor {
    pub center: i64,
    pub power: usize,
    pub steps: Vec<(i64, Rational)>,
    pub low: usize,
    pub unknowns: usize,
}

/// The degrees of `M` worth a Taylor form (Symbolica's bounds: a shorter one
/// is left to ordinary freezing, a longer one would cost quadratic work).
const TAYLOR_DEGREES: std::ops::RangeInclusive<usize> = 16..=512;

/// The fixed shift centers tried besides the root mean.
const TAYLOR_CENTERS: std::ops::RangeInclusive<i64> = -6..=6;

/// Largest `|c|` of a root mean used as a center.
const TAYLOR_MEAN_BOUND: u64 = 64;

/// The centers kept for the Newton steps: those with the smallest guesses
/// of `M(c)` (Symbolica 7c2d58a22's `MAX_CENTERS`).
const TAYLOR_MAX_CENTERS: usize = 4;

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

/// `P <- a + (x - c) P` (ascending coefficients), in place.
fn nest(poly: &mut Vec<Integer>, c: &Integer, mut a: Integer) {
    for v in poly.iter_mut() {
        a = &a - &(c * &*v);
        std::mem::swap(&mut a, v);
    }
    poly.push(a);
}

/// The guesses of shifted or Newton coefficients: B4's scaled value with the
/// common denominator learned so far, else maximal-quotient reconstruction
/// within the margin (Symbolica 7c2d58a22's `Coefficients`).
#[derive(Clone)]
struct Guesses<'a> {
    modulus: &'a Integer,
    bound: &'a Integer,
    scale: Integer,
}

impl Guesses<'_> {
    /// `(height, guess)` of the CRT value `value`.
    fn guess(&self, value: &Integer) -> Option<(Integer, Rational)> {
        if let Some(q) = scaled(value, &self.scale, self.modulus, self.bound) {
            return Some((q.numerator_ref().abs() * q.denominator_ref(), q));
        }
        let residue = value % self.modulus;
        let q = Rational::maximal_quotient_reconstruction(&residue, self.modulus, None).ok()?;
        let height = q.numerator_ref().abs() * q.denominator_ref();
        (&height < self.bound).then_some((height, q))
    }

    /// A guessed denominator joins the common one (while below the modulus).
    fn learn(&mut self, q: &Rational) {
        if !q.denominator_ref().is_one() && self.scale < *self.modulus {
            self.scale = self.scale.lcm(q.denominator_ref());
        }
    }
}

impl Taylor {
    /// The unknown middle coefficients.
    pub(super) fn unknowns(&self) -> usize {
        self.unknowns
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

    /// The Newton expansion of the numerator values `residues` (ascending,
    /// CRT residues modulo `modulus`; `image` the numerator of the last
    /// image, modulo `prime`) when it leaves fewer than `budget` unknowns
    /// (the unfrozen values of ordinary freezing), Symbolica 7c2d58a22's
    /// `Expansion::predict`: of the root mean and the centers `-6..=6`, the
    /// four whose values `M(c)` have the smallest guesses (no oracle value at
    /// a center is needed, so it may be a pole; center 0 only beside others);
    /// at the best one the low and high runs of guessed Taylor coefficients,
    /// and, when that leaves unknowns, the low steps at mixed centers (each
    /// step the smallest guess, [`Self::newton`]) if they leave fewer. A
    /// guess is B4's scaled value with the common denominator of the frozen
    /// values (grown by the denominators of the low steps), else a
    /// maximal-quotient reconstruction within the margin. `mutate` (test
    /// hook): the first known step moved by one.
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
        let guesses = Guesses {
            modulus,
            bound,
            scale: common_denominator(frozen, modulus),
        };
        let mean = Self::root_mean(image, prime, m);
        let mut choices: Vec<(Integer, i64, Integer)> = mean
            .into_iter()
            .chain(TAYLOR_CENTERS.filter(|&c| Some(c) != mean))
            .filter_map(|c| {
                let value = evaluate(poly, &Integer::from(c));
                guesses.guess(&value).map(|(height, _)| (height, c, value))
            })
            .collect();
        choices.sort_by(|a, b| a.0.cmp(&b.0));
        choices.truncate(TAYLOR_MAX_CENTERS);
        let center = choices.first()?.1;
        if center == 0 && choices.len() == 1 {
            return None;
        }
        let mut shifted = poly.to_vec();
        shift(&mut shifted, &Integer::from(center));
        let mut single = guesses.clone();
        let mut steps = Vec::with_capacity(m + 1);
        for c in &shifted {
            let Some((_, q)) = single.guess(c) else {
                break;
            };
            single.learn(&q);
            steps.push((center, q));
        }
        let low = steps.len();
        let mut best = Self::finish(power, center, steps, &shifted[low..], &single);
        if choices.len() > 1 && best.unknowns != 0 {
            let mixed = Self::newton(power, poly.to_vec(), choices, guesses);
            if mixed.unknowns < best.unknowns {
                best = mixed;
            }
        }
        if mutate {
            // The first known step (a moved unknown one would be absorbed).
            let k = if best.low > 0 { 0 } else { best.unknowns };
            if let Some(step) = best.steps.get_mut(k) {
                step.1 = &step.1 + &Rational::one();
            }
        }
        (best.unknowns < budget).then_some(best)
    }

    /// After the low steps, the quotient left in powers of `x - center`
    /// (`tail`, ascending) read from its high end (Symbolica's `finish`).
    fn finish(
        power: usize,
        center: i64,
        mut steps: Vec<(i64, Rational)>,
        tail: &[Integer],
        guesses: &Guesses<'_>,
    ) -> Self {
        let low = steps.len();
        steps.resize(low + tail.len(), (center, Rational::zero()));
        let mut unknowns = tail.len();
        for c in tail.iter().rev() {
            let Some((_, q)) = guesses.guess(c) else {
                break;
            };
            unknowns -= 1;
            steps[low + unknowns].1 = q;
        }
        Self {
            center,
            power,
            steps,
            low,
            unknowns,
        }
    }

    /// The low steps at mixed centers: divide by `x - c` for the center `c`
    /// (of `choices`) whose value has the smallest guess, as long as one has
    /// a guess; the divisions use the integer representatives of the CRT
    /// residues (the values at the other centers are divided differences,
    /// exact), the guesses enter only the steps (Symbolica 7c2d58a22's
    /// `newton`).
    fn newton(
        power: usize,
        mut coefficients: Vec<Integer>,
        choices: Vec<(Integer, i64, Integer)>,
        mut guesses: Guesses<'_>,
    ) -> Self {
        let center = choices[0].1;
        let mut values: Vec<(i64, Integer)> = choices.into_iter().map(|(_, c, value)| (c, value)).collect();
        let mut steps: Vec<(i64, Rational)> = Vec::with_capacity(coefficients.len());
        while steps.len() < coefficients.len() {
            let next = values
                .iter()
                .enumerate()
                .filter_map(|(i, (_, value))| guesses.guess(value).map(|(height, q)| (height, i, q)))
                .min_by(|a, b| a.0.cmp(&b.0));
            let Some((_, i, q)) = next else {
                break;
            };
            let c = values[i].0;
            guesses.learn(&q);
            let x = Integer::from(c);
            let tail = &mut coefficients[steps.len()..];
            steps.push((c, q));
            // Synthetic division by x - c: P(c) in tail[0], the quotient in
            // tail[1..].
            for j in (1..tail.len()).rev() {
                let carry = &tail[j] * &x;
                tail[j - 1] += carry;
            }
            for (y, value) in values.iter_mut() {
                *value = if *y == c {
                    evaluate(&tail[1..], &x)
                } else {
                    (&*value - &tail[0]).quot_rem(&Integer::from(*y - c)).0
                };
            }
        }
        let low = steps.len();
        let mut rest = coefficients.split_off(low);
        shift(&mut rest, &Integer::from(center));
        Self::finish(power, center, steps, &rest, &guesses)
    }

    /// The numerator's coefficients (ascending, degree `power + m`) when
    /// every step is known; `None` otherwise or for a zero leading
    /// coefficient.
    pub(super) fn expand(&self) -> Option<Vec<Rational>> {
        if self.unknowns != 0 {
            return None;
        }
        let mut lcm = Integer::one();
        for (_, q) in &self.steps {
            lcm = lcm.lcm(q.denominator_ref());
        }
        let mut integral: Vec<Integer> = Vec::with_capacity(self.steps.len());
        for (c, q) in self.steps.iter().rev() {
            let a = q.numerator_ref() * &lcm.quot_rem(q.denominator_ref()).0;
            nest(&mut integral, &Integer::from(*c), a);
        }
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
            steps: self.steps.iter().map(|(c, q)| (*c, q * factor)).collect(),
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

    /// `a_0 + (x - c_0) (a_1 + (x - c_1) (...))` in ascending monomial
    /// coefficients.
    fn from_newton(steps: &[(i64, Integer)]) -> Vec<Integer> {
        let mut poly = vec![];
        for (c, a) in steps.iter().rev() {
            nest(&mut poly, &Integer::from(*c), a.clone());
        }
        poly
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
    /// unknown (the fixed centers: its root mean is no small integer, and no
    /// mixed centers do better); a form without unknowns expands to the
    /// numerator; `mutate` moves the first step; short monomial coefficients
    /// give center 0 beside others (Symbolica 7c2d58a22: the monomials), but
    /// not alone; a zero coefficient, a degree below 16 or a budget the
    /// middle does not beat give none. Newton steps alternating between the
    /// centers 1 and -2 with short coefficients (no single center has short
    /// Taylor coefficients) give a form without unknowns at mixed centers.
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
        assert_eq!((form.center, form.power, form.low, form.unknowns()), (3, 2, 6, 9));
        assert!(form.steps.iter().all(|(c, _)| *c == 3));
        for k in (0..6).chain(15..=20) {
            assert_eq!(form.steps[k].1, Rational::from(b[k].clone()), "b_{k}");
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
        // mutate: the first step moved by one
        let mutated = Taylor::predict(&residues, &image, prime, &frozen, &modulus, &bound, 22, true).unwrap();
        assert_eq!(mutated.steps[0].1, &form.steps[0].1 + &Rational::one());
        assert_ne!(mutated.expand(), Some(expected));
        // short monomial coefficients: center 0 beside others gives the
        // monomials; center 0 alone (every other value beyond the margin, no
        // small root mean) gives none
        let plain: Vec<Integer> = (0..=20i64).map(|k| Integer::from(k + 1)).collect();
        let (residues, image) = lifted(&plain, 0, &modulus, prime);
        let form = Taylor::predict(&residues, &image, prime, &frozen[1..], &modulus, &bound, 21, false)
            .expect("center 0 beside others");
        assert_eq!((form.center, form.unknowns()), (0, 0));
        assert_eq!(form.expand(), Some(plain.iter().cloned().map(Rational::from).collect()));
        // (degree 21: at -1 an even count of h would cancel)
        let mut lonely = vec![h.clone(); 22];
        lonely[0] = Integer::one();
        let (residues, image) = lifted(&lonely, 0, &modulus, prime);
        assert!(Taylor::predict(&residues, &image, prime, &frozen, &modulus, &bound, 22, false).is_none());
        // a zero coefficient (not dense), or a degree below 16: none
        let mut sparse = monomials.clone();
        sparse[4] = Integer::zero();
        let (residues, image) = lifted(&sparse, 1, &modulus, prime);
        assert!(Taylor::predict(&residues, &image, prime, &frozen, &modulus, &bound, 22, false).is_none());
        let short = from_taylor(&small[..15], -5);
        let (residues, image) = lifted(&short, 1, &modulus, prime);
        assert!(Taylor::predict(&residues, &image, prime, &frozen[..16], &modulus, &bound, 16, false).is_none());
        // mixed centers: steps alternating at 1 and -2, of degree 200
        let steps: Vec<(i64, Integer)> =
            (0..=200i64).map(|k| (if k % 2 == 0 { 1 } else { -2 }, Integer::from(k % 5 + 1))).collect();
        let mixed = from_newton(&steps);
        assert!(mixed.iter().all(|a| !a.is_zero()));
        for c in [1i64, -2] {
            let mut taylor = mixed.clone();
            shift(&mut taylor, &Integer::from(c));
            assert!(taylor.iter().any(|v| v.abs() >= bound), "center {c}: short Taylor coefficients");
        }
        let (residues, image) = lifted(&mixed, 0, &modulus, prime);
        let frozen = vec![None; residues.len()];
        let form = Taylor::predict(&residues, &image, prime, &frozen, &modulus, &bound, 201, false)
            .expect("a form at mixed centers");
        assert_eq!(form.unknowns(), 0);
        assert!(form.steps.iter().any(|(c, _)| *c != form.steps[0].0), "one center only");
        assert_eq!(form.expand(), Some(mixed.iter().cloned().map(Rational::from).collect()));
    }
}
