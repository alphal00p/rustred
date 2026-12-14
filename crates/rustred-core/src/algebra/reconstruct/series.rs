//! Truncated power series over `Zp64` and their Pade approximants.
//!
//! A series sweep (`solver::tangent_sweep::SeriesOptions`) gives every
//! coefficient as its first `N` Taylor coefficients in `t = d - d0` modulo a
//! prime. The coefficient is a rational function of `d`; [`pade`] finds it from
//! the series by the extended Euclidean algorithm on `(t^N, s)` with Monagan's
//! maximal quotient rule (*Maximal quotient rational reconstruction*, ISSAC
//! 2004; von zur Gathen and Gerhard, *Modern Computer Algebra*, sec. 5.9):
//! among the pairs `(r_i, t_i)` with `r_i = t_i s mod t^N` and `t_i(0) != 0`, the
//! one after the largest quotient. [`unique_pade`] is the same reconstruction for
//! the exact series driver (`solver::tangent_sweep::exact`), refused unless the
//! largest quotient is the only one of its degree and no convergent with a pole
//! at the origin matches it. [`series_quotient`] and [`taylor_shift`] make the
//! series of a known rational function (a demand's coefficients, a check).

use std::sync::Arc;

use symbolica::domains::finite_field::Zp64;
use symbolica::domains::{Field, RingOps};
use symbolica::poly::PolyVariable;
use symbolica::poly::univariate::UnivariatePolynomial;
use symbolica::prelude::Ring;

use super::Zp;
use super::poly;

/// `f(x0 + t)` as a polynomial in `t` (a Taylor shift), coefficients from degree
/// zero; the zero polynomial is `[0]`.
pub fn taylor_shift(field: &Zp64, coefficients: &[Zp], x0: &Zp) -> Vec<Zp> {
    // Horner in t: g = g * (t + x0) + c.
    let mut shifted: Vec<Zp> = Vec::with_capacity(coefficients.len());
    for coefficient in coefficients.iter().rev() {
        shifted.push(field.zero());
        for i in (0..shifted.len()).rev() {
            let lower = if i == 0 { field.zero() } else { shifted[i - 1] };
            let mut value = field.mul(&shifted[i], x0);
            field.add_assign(&mut value, &lower);
            shifted[i] = value;
        }
        field.add_assign(&mut shifted[0], coefficient);
    }
    poly::trim(field, &mut shifted);
    shifted
}

/// The first `orders` coefficients of `numerator / denominator` as a power
/// series; `None` when the denominator vanishes at zero.
pub fn series_quotient(
    field: &Zp64,
    numerator: &[Zp],
    denominator: &[Zp],
    orders: usize,
) -> Option<Vec<Zp>> {
    let first = denominator.first().filter(|value| !field.is_zero(value))?;
    let inverse = field.inv(first);
    let mut series = vec![field.zero(); orders];
    for k in 0..orders {
        let mut value = numerator.get(k).copied().unwrap_or_else(|| field.zero());
        for j in 1..denominator.len().min(k + 1) {
            field.sub_mul_assign(&mut value, &denominator[j], &series[k - j]);
        }
        series[k] = field.mul(&value, &inverse);
    }
    Some(series)
}

/// A Pade approximant `numerator / denominator` of a truncated series, in
/// lowest terms with `denominator(0) = 1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pade {
    pub numerator: Vec<Zp>,
    pub denominator: Vec<Zp>,
    /// Orders of the series beyond the `deg numerator + deg denominator + 1`
    /// that fix the approximant. With no order to spare any split of the degrees
    /// fits the series, so only an approximant with a surplus of at least one
    /// is the rational function itself (up to an unlucky series).
    pub surplus: usize,
}

impl Pade {
    /// `(deg numerator, deg denominator)`.
    pub fn degrees(&self) -> (usize, usize) {
        (
            poly::degree(&self.numerator),
            poly::degree(&self.denominator),
        )
    }

    /// The orders that fix the approximant: `deg numerator + deg denominator +
    /// 1`.
    pub fn orders_used(&self) -> usize {
        let (numerator, denominator) = self.degrees();
        numerator + denominator + 1
    }

    /// The value at `t`; `None` where the denominator vanishes.
    pub fn evaluate(&self, field: &Zp64, t: &Zp) -> Option<Zp> {
        let denominator = poly::horner(field, &self.denominator, t);
        if field.is_zero(&denominator) {
            return None;
        }
        Some(field.mul(
            &poly::horner(field, &self.numerator, t),
            &field.inv(&denominator),
        ))
    }
}

/// The Pade approximant of the truncated series `series` (its coefficients from
/// order zero) by maximal quotient rational reconstruction; `None` for an empty
/// series. The zero series gives `0 / 1`.
pub fn pade(field: &Zp64, series: &[Zp]) -> Option<Pade> {
    let orders = series.len();
    if orders == 0 {
        return None;
    }
    // Symbolica's maximal-quotient Pade (community 2f09f455) applies the same
    // rule: the greatest surplus, ties to the smaller denominator degree,
    // `t_i(0) != 0`, denominator one at `t = 0`. Its pairs are coprime (a common
    // factor divides `t^N` and `t_i(0) != 0`), so no gcd is needed.
    let variable: Arc<PolyVariable> = PolyVariable::Temporary(0).into();
    let found = UnivariatePolynomial::from_coefficients(field, series.to_vec(), variable)
        .rational_reconstruct_mod_pow(orders)?;
    let coefficients = |polynomial: &UnivariatePolynomial<Zp64>| {
        let mut out = polynomial.coefficients().to_vec();
        poly::trim(field, &mut out);
        out
    };
    Some(Pade {
        numerator: coefficients(&found.numerator),
        denominator: coefficients(&found.denominator),
        surplus: found.surplus,
    })
}

/// The Pade approximant after the largest quotient of the extended Euclidean
/// algorithm on `(t^N, s)`, for a driver that must know it is the only one:
/// Symbolica's maximal-quotient reconstruction of the coefficient slice
/// (`UnivariatePolynomial::rational_reconstruct_coefficients`), refused when
/// another admissible convergent ties its surplus (`has_tie`: no unique
/// approximant) or when a convergent whose denominator vanishes at `t = 0`
/// matches or beats it (`has_pole_at_origin`: a series has no pole there, and
/// such a pair does not reproduce the series once its common powers of `t` are
/// cancelled). `None` for an empty series. Its surplus is the largest
/// quotient's degree minus one, and `denominator(0) = 1`. The zero series gives
/// `0 / 1` with all orders but one unused.
///
/// The former RustRed Euclid (kept as the tests' reference) also accepted the
/// latter two kinds, with approximants that do not reproduce the series (e.g.
/// `1 + t^3 mod t^4` gave `1 / 1`); every other answer is the same.
pub fn unique_pade(field: &Zp64, series: &[Zp]) -> Option<Pade> {
    let orders = series.len();
    if orders == 0 {
        return None;
    }
    if series.iter().all(|value| field.is_zero(value)) {
        return Some(Pade {
            numerator: vec![field.zero()],
            denominator: vec![field.one()],
            surplus: orders - 1,
        });
    }
    let found = UnivariatePolynomial::rational_reconstruct_coefficients(field, series, orders)?;
    if found.has_tie() || found.has_pole_at_origin() {
        return None;
    }
    let mut numerator = found.numerator;
    let mut denominator = found.denominator;
    poly::trim(field, &mut numerator);
    poly::trim(field, &mut denominator);
    if numerator.is_empty() || denominator.first().is_none_or(|value| !field.is_one(value)) {
        return None;
    }
    Some(Pade {
        numerator,
        denominator,
        surplus: found.surplus,
    })
}

#[cfg(test)]
mod tests {
    use symbolica::domains::finite_field::FiniteFieldCore;

    use super::*;

    // ---- the former RustRed `unique_pade` (extended Euclid), the reference of the A/B census ----

    /// The extended Euclidean algorithm on `(t^N, s)` (`N = orders`, `s` nonzero and
    /// trimmed): `visit(r_i, t_i, quotient)` for every pair with `r_i = t_i s mod t^N`
    /// and `r_i != 0`, `quotient` the degree of `q_i = r_{i-1} div r_i`, so that
    /// `deg r_i + deg t_i = N - quotient`.
    fn euclid(field: &Zp64, s: Vec<Zp>, orders: usize, mut visit: impl FnMut(&[Zp], &[Zp], usize)) {
        let mut r0 = vec![field.zero(); orders + 1];
        r0[orders] = field.one();
        let mut r1 = s;
        let mut t0 = vec![field.zero()];
        let mut t1 = vec![field.one()];
        while !poly::is_zero(field, &r1) {
            let (q, r) = poly::div_rem(field, &r0, &r1);
            visit(&r1, &t1, poly::degree(&q));
            let t = sub_mul(field, &t0, &q, &t1);
            r0 = std::mem::replace(&mut r1, r);
            t0 = std::mem::replace(&mut t1, t);
        }
    }

    /// Reference (the former `unique_pade`, RustRed Euclid): the Pade approximant after the largest quotient of the extended Euclidean
    /// algorithm on `(t^N, s)`, for a driver that must know it is the only one:
    /// `None` for an empty series, for two quotients of the largest degree (no
    /// unique approximant) and for a largest quotient of degree zero (no order
    /// unused). Its surplus is the largest quotient's degree minus one, and
    /// `denominator(0) = 1`.
    ///
    /// The pair `(r_i, t_i)` has no common factor but powers of `t` (`r_i = t_i s +
    /// u_i t^N` with `gcd(t_i, u_i) = 1`), and `r_i = t_i s mod t^N` vanishes at
    /// `t = 0` to at least the order of `t_i`: once the common powers are removed the
    /// denominator does not vanish at zero (a series has no pole there; a
    /// denominator that still did would be refused, `None`). The zero series gives
    /// `0 / 1` with all orders but one unused.
    fn unique_pade_euclid(field: &Zp64, series: &[Zp]) -> Option<Pade> {
        let orders = series.len();
        if orders == 0 {
            return None;
        }
        let mut s = series.to_vec();
        poly::trim(field, &mut s);
        if poly::is_zero(field, &s) {
            return Some(Pade {
                numerator: vec![field.zero()],
                denominator: vec![field.one()],
                surplus: orders - 1,
            });
        }
        let mut best: Option<(usize, Vec<Zp>, Vec<Zp>)> = None;
        let mut tie = false;
        euclid(field, s, orders, |r, t, quotient| match &best {
            Some((top, _, _)) if quotient < *top => {}
            Some((top, _, _)) if quotient == *top => tie = true,
            _ => {
                best = Some((quotient, r.to_vec(), t.to_vec()));
                tie = false;
            }
        });
        let (quotient, mut numerator, mut denominator) = best?;
        if tie || quotient == 0 {
            return None;
        }
        // Both are nonzero (`r_i != 0`, `t_i != 0`), so neither empties.
        let common = poly::low_degree(field, &numerator).min(poly::low_degree(field, &denominator));
        numerator.drain(..common);
        denominator.drain(..common);
        let scale = field.try_inv(&denominator[0])?;
        for value in numerator.iter_mut().chain(denominator.iter_mut()) {
            field.mul_assign(value, &scale);
        }
        Some(Pade {
            numerator,
            denominator,
            surplus: quotient - 1,
        })
    }

    /// `a - q b`, trimmed.
    fn sub_mul(field: &Zp64, a: &[Zp], q: &[Zp], b: &[Zp]) -> Vec<Zp> {
        let mut out = a.to_vec();
        if out.len() < q.len() + b.len() {
            out.resize(q.len() + b.len(), field.zero());
        }
        for (i, x) in q.iter().enumerate() {
            if field.is_zero(x) {
                continue;
            }
            for (j, y) in b.iter().enumerate() {
                field.sub_mul_assign(&mut out[i + j], x, y);
            }
        }
        poly::trim(field, &mut out);
        out
    }

    const PRIME: u64 = (1 << 61) - 1;

    struct Random(u64);

    impl Random {
        fn next(&mut self, field: &Zp64) -> Zp {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            field.to_element(self.0 % PRIME)
        }
    }

    #[test]
    fn shifts_and_quotients_are_taylor_coefficients() {
        let field = Zp64::new(PRIME);
        let e = |value: u64| field.to_element(value);
        // (x0 + t)^2 = x0^2 + 2 x0 t + t^2.
        let shifted = taylor_shift(&field, &[e(0), e(0), e(1)], &e(5));
        assert_eq!(shifted, vec![e(25), e(10), e(1)]);
        assert_eq!(taylor_shift(&field, &[], &e(5)), vec![e(0)]);
        // 1 / (1 - t) = 1 + t + t^2 + ...
        let minus_one = field.neg(&e(1));
        let series = series_quotient(&field, &[e(1)], &[e(1), minus_one], 5).unwrap();
        assert_eq!(series, vec![e(1); 5]);
        assert!(series_quotient(&field, &[e(1)], &[e(0), e(1)], 3).is_none());
        // Its Pade is 1 / (1 - t), with all but two orders to spare.
        let found = pade(&field, &series).unwrap();
        assert_eq!(found.numerator, vec![e(1)]);
        assert_eq!(found.denominator, vec![e(1), minus_one]);
        assert_eq!((found.orders_used(), found.surplus), (2, 3));
        let zero = pade(&field, &[e(0); 4]).unwrap();
        assert_eq!((zero.degrees(), zero.surplus), ((0, 0), 3));
        assert!(pade(&field, &[]).is_none());
    }

    /// Random rational functions of degrees up to 150 / 150: from `a + b + 1 +
    /// extra` orders (`extra >= 1`) the approximant is the function, with
    /// `extra` orders to spare; from `a + b` orders it is not.
    #[test]
    fn pade_recovers_random_rational_functions_with_an_order_to_spare() {
        let field = Zp64::new(PRIME);
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        let cases = [
            (0usize, 0usize),
            (3, 0),
            (0, 4),
            (5, 7),
            (34, 32),
            (123, 116),
            (150, 150),
            (1, 149),
        ];
        for (a, b) in cases {
            for extra in [0usize, 1, 2, 10] {
                let numerator: Vec<Zp> = (0..=a).map(|_| random.next(&field)).collect();
                let mut denominator: Vec<Zp> = (0..=b).map(|_| random.next(&field)).collect();
                if field.is_zero(&denominator[0]) {
                    denominator[0] = field.one();
                }
                let x = random.next(&field);
                let want = field.mul(
                    &poly::horner(&field, &numerator, &x),
                    &field.inv(&poly::horner(&field, &denominator, &x)),
                );
                let orders = a + b + 1 + extra;
                let series = series_quotient(&field, &numerator, &denominator, orders).unwrap();
                if extra > 0 {
                    let found = pade(&field, &series).unwrap();
                    assert_eq!(found.evaluate(&field, &x), Some(want), "{a}/{b}+{extra}");
                    assert_eq!(found.degrees(), (a, b), "{a}/{b}+{extra}");
                    assert_eq!(found.surplus, extra, "{a}/{b}+{extra}");
                    // The driver's variant takes the same (and only) largest quotient.
                    assert_eq!(unique_pade(&field, &series), Some(found), "{a}/{b}+{extra}");
                } else if a + b > 0 {
                    let short = pade(&field, &series[..orders - 1]).unwrap();
                    assert_ne!(short.evaluate(&field, &x), Some(want), "{a}/{b} one short");
                    assert_eq!(short.surplus, 0, "{a}/{b} one short");
                }
            }
        }
    }

    /// Whether the approximant's own series agrees with `series` on all its orders.
    fn reproduces(field: &Zp64, pade: &Pade, series: &[Zp]) -> bool {
        series_quotient(field, &pade.numerator, &pade.denominator, series.len())
            .is_some_and(|own| own.iter().zip(series).all(|(a, b)| a == b))
    }

    /// A/B of `unique_pade` (Symbolica's reconstruction with its tie and pole flags) against the
    /// former RustRed Euclid, on every series of `Z_3^N` (2 <= N <= 8), `Z_5^N` (N <= 6) and
    /// `Z_7^N` (N <= 5), and on 40,000 series at `2^61 - 1` (half of them random, half the
    /// series of random rational functions of degrees up to 4 / 4 with 0 to 3 orders to spare):
    /// where both accept, the approximant is the same and reproduces the series; every series
    /// that only the reference accepts has an approximant that does not reproduce it; the new
    /// one never accepts alone.
    #[test]
    fn unique_pade_is_the_euclid_answer_or_refuses_a_non_reproducing_one() {
        // same, both refuse, reference only, new only, different approximant
        let classify = |field: &Zp64, series: &[Zp]| -> usize {
            let new = unique_pade(field, series);
            let old = unique_pade_euclid(field, series);
            match (&new, &old) {
                (Some(a), Some(b)) if a == b => {
                    assert!(reproduces(field, a, series), "{series:?}");
                    0
                }
                (None, None) => 1,
                (None, Some(b)) => {
                    assert!(!reproduces(field, b, series), "{series:?}: {b:?}");
                    2
                }
                (Some(_), None) => 3,
                (Some(_), Some(_)) => 4,
            }
        };
        let mut counts = [0usize; 5];
        for (prime, lengths) in [(3u64, 2..=8usize), (5, 1..=6), (7, 1..=5)] {
            let field = Zp64::new(prime);
            for length in lengths {
                let total = prime.pow(length as u32);
                for index in 0..total {
                    let mut rest = index;
                    let series: Vec<Zp> = (0..length)
                        .map(|_| {
                            let digit = rest % prime;
                            rest /= prime;
                            field.to_element(digit)
                        })
                        .collect();
                    counts[classify(&field, &series)] += 1;
                }
            }
        }
        let small = counts;
        let field = Zp64::new(PRIME);
        let mut random = Random(0x2545_f491_4f6c_dd1d);
        for case in 0..40_000usize {
            let series: Vec<Zp> = if case % 2 == 0 {
                let length = 1 + case / 2 % 10;
                (0..length).map(|_| random.next(&field)).collect()
            } else {
                let (a, b, extra) = (case / 2 % 5, case / 10 % 5, case / 50 % 4);
                let numerator: Vec<Zp> = (0..=a).map(|_| random.next(&field)).collect();
                let mut denominator: Vec<Zp> = (0..=b).map(|_| random.next(&field)).collect();
                if field.is_zero(&denominator[0]) {
                    denominator[0] = field.one();
                }
                series_quotient(&field, &numerator, &denominator, a + b + 1 + extra).unwrap()
            };
            counts[classify(&field, &series)] += 1;
        }
        eprintln!(
            "unique_pade A/B: small fields {small:?}, all {counts:?} (same, both refuse, reference only, new \
             only, different)"
        );
        assert_eq!(small.iter().sum::<usize>(), 9_837 + 19_530 + 19_607);
        assert_eq!((counts[3], counts[4]), (0, 0), "{counts:?}");
        assert!(
            small[2] > 0,
            "the reference accepts non-reproducing approximants: {small:?}"
        );
        // The example of the former driver: 1 + t^3 mod t^4.
        let e = |value: u64| field.to_element(value);
        let series = [e(1), e(0), e(0), e(1)];
        let old = unique_pade_euclid(&field, &series).expect("the reference accepts it");
        assert!(!reproduces(&field, &old, &series), "{old:?}");
        assert_eq!(unique_pade(&field, &series), None);
    }
}
