//! Truncated power series over `Zp64` and their Pade approximants.
//!
//! A series sweep (`solver::tangent_sweep::SeriesOptions`) gives every
//! coefficient as its first `N` Taylor coefficients in `t = d - d0` modulo a
//! prime. The coefficient is a rational function of `d`; [`pade`] finds it from
//! the series by the extended Euclidean algorithm on `(t^N, s)` with Monagan's
//! maximal quotient rule (*Maximal quotient rational reconstruction*, ISSAC
//! 2004; von zur Gathen and Gerhard, *Modern Computer Algebra*, sec. 5.9):
//! among the pairs `(r_i, t_i)` with `r_i = t_i s mod t^N` and `t_i(0) != 0`, the
//! one after the largest quotient. [`unique_pade`] is the same algorithm for the
//! exact series driver (`solver::tangent_sweep::exact`), which needs the largest
//! quotient to be the only one of its degree. [`series_quotient`] and [`taylor_shift`] make the series of a known
//! rational function (a demand's coefficients, a check).

use symbolica::domains::finite_field::Zp64;
use symbolica::domains::{Field, RingOps};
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

/// The Pade approximant of the truncated series `series` (its coefficients from
/// order zero) by maximal quotient rational reconstruction; `None` for an empty
/// series. The zero series gives `0 / 1`.
pub fn pade(field: &Zp64, series: &[Zp]) -> Option<Pade> {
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
    // The pair after the largest quotient has the most orders to spare; the
    // first of them with t_i(0) != 0.
    let mut best: Option<(Vec<Zp>, Vec<Zp>, usize)> = None;
    euclid(field, s, orders, |r, t, quotient| {
        if best.as_ref().is_none_or(|(_, _, best)| quotient > *best) && !field.is_zero(&t[0]) {
            best = Some((r.to_vec(), t.to_vec(), quotient));
        }
    });
    let (numerator, denominator, _) = best?;
    let (numerator, denominator) = poly::normalise(field, &numerator, &denominator)?;
    let used = poly::degree(&numerator) + poly::degree(&denominator) + 1;
    Some(Pade {
        numerator,
        denominator,
        surplus: orders.saturating_sub(used),
    })
}

/// The Pade approximant after the largest quotient of the extended Euclidean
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
pub fn unique_pade(field: &Zp64, series: &[Zp]) -> Option<Pade> {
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

#[cfg(test)]
mod tests {
    use symbolica::domains::finite_field::FiniteFieldCore;

    use super::*;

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
}
