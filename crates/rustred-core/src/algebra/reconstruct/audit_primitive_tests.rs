//! Regression tests from the adversarial audit of the primitives (review of
//! #23, finding 4 and the robustness checks): an unlucky first prime, large
//! coefficients, Wang/MQRR consistency and primes above 2^63. Adapted from
//! the auditor's scratch tests, with the assertions turned into the contract
//! the fixes establish. (Findings 2-3 concerned the Newton/Thiele
//! interpolators of the former FireFly driver.)

use rand::{Rng, SeedableRng, rngs::StdRng};
use symbolica::domains::Field;
use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};
use symbolica::domains::integer::Integer;
use symbolica::domains::rational::Rational;

use super::lift::{Lift, LiftStatus};
use super::poly::{horner, normalise};
use super::rational::{RationalFunction, mqrr_reconstruction, wang_reconstruction};

fn q(v: i64) -> Rational {
    Rational::from(Integer::from(v))
}

fn qi(v: Integer) -> Rational {
    Rational::from(v)
}

fn prev_prime(mut c: u64) -> u64 {
    if c.is_multiple_of(2) {
        c -= 1;
    }
    while !Integer::from(c).is_prime(0) {
        c -= 2;
    }
    c
}

/// Descending primes below 2^62, skipping 2^61 - 1.
fn primes(count: usize) -> Vec<u64> {
    let mut out = Vec::with_capacity(count);
    let mut c = (1u64 << 62) - 1;
    while out.len() < count {
        c = prev_prime(c);
        if c != (1 << 61) - 1 {
            out.push(c);
        }
        c -= 2;
    }
    out
}

/// Review #23 finding 4: an unlucky FIRST prime (it divides the leading
/// numerator coefficient) used to make every later prime a ShapeMismatch.
/// A strictly larger shape now restarts the accumulation.
#[test]
fn a3_lift_recovers_from_an_unlucky_first_prime() {
    let primes = primes(8);
    let p0 = primes[0];
    let f = RationalFunction {
        numerator: vec![q(1), q(1), qi(Integer::from(p0))],
        denominator: vec![q(1), q(2)],
    };
    let mut lift = Lift::default();
    let mut statuses = Vec::new();
    for &p in &primes {
        let field = Zp64::new(p);
        let (n, d) = f.image(&field).unwrap();
        let (n, d) = normalise(&field, &n, &d).unwrap();
        let status = lift.add(&field, &n, &d);
        statuses.push(status);
        if status == LiftStatus::Stable {
            break;
        }
    }
    assert_eq!(statuses[1], LiftStatus::Restarted, "{statuses:?}");
    assert_eq!(statuses.last(), Some(&LiftStatus::Stable), "{statuses:?}");
    assert_eq!(lift.result(), Some(&f));
    assert!(!lift.primes().contains(&p0));
}

/// Large coefficients (200 to 960 bits): never a wrong `Stable`.
#[test]
fn a4_large_coefficients_are_never_stable_wrong() {
    let primes = primes(40);
    let mut rng = StdRng::seed_from_u64(5);
    for trial in 0..20 {
        let bits_n = 200 + 40 * trial;
        let mut num = Integer::one();
        for _ in 0..bits_n / 60 {
            num = &(&num * &Integer::from(1u64 << 60))
                + &Integer::from(rng.random_range(1u64..(1 << 60)));
        }
        let mut den = Integer::one();
        for _ in 0..2 {
            den = &(&den * &Integer::from(1u64 << 50))
                + &Integer::from(rng.random_range(1u64..(1 << 50)));
        }
        let c = &qi(num) / &qi(den);
        let f = RationalFunction {
            numerator: vec![c.clone(), q(1)],
            denominator: vec![q(1)],
        };
        let mut lift = Lift::default();
        let mut stable = false;
        for &p in &primes {
            let field = Zp64::new(p);
            let (n, d) = f.image(&field).unwrap();
            if lift.add(&field, &n, &d) == LiftStatus::Stable {
                assert_eq!(lift.result(), Some(&f), "trial {trial}");
                stable = true;
                break;
            }
        }
        assert!(stable, "trial {trial}");
    }
}

/// Wang and MQRR never return a value inconsistent with its residue.
#[test]
fn a4b_wang_and_mqrr_outputs_are_consistent_with_the_residue() {
    let m = Integer::from(prev_prime(1 << 62)) * Integer::from(prev_prime((1 << 62) - 100));
    let mut rng = StdRng::seed_from_u64(1);
    for _ in 0..2000 {
        let v = (&Integer::from(rng.random::<u64>()) * &Integer::from(rng.random::<u64>())) % &m;
        for r in [wang_reconstruction(&v, &m), mqrr_reconstruction(&v, &m)]
            .into_iter()
            .flatten()
        {
            let back = (&r.numerator() * &r.denominator().mod_inverse(&m)) % &m;
            let back = if back < Integer::zero() {
                back + m.clone()
            } else {
                back
            };
            assert_eq!(back, v);
        }
    }
}

/// Primes above 2^63 (up to 2^64 - 59) in images, evaluation and lifting.
#[test]
fn a6_primes_above_2_63() {
    let mut primes = Vec::new();
    let mut c = u64::MAX;
    while primes.len() < 6 {
        c = prev_prime(c - 1);
        primes.push(c);
    }
    let f = RationalFunction {
        numerator: vec![q(-3), q(0), q(7), q(-1000000007)],
        denominator: vec![q(1), q(-5), q(11)],
    };
    let mut lift = Lift::default();
    let mut rng = StdRng::seed_from_u64(3);
    for &p in &primes {
        let field = Zp64::new(p);
        let (en, ed) = f.image(&field).unwrap();
        let (n, d) = normalise(&field, &en, &ed).unwrap();
        // The normalised image agrees with the evaluation of f.
        for _ in 0..8 {
            let x = field.to_element(rng.random_range(1..p));
            if let Some(y) = f.evaluate(&field, &x) {
                let image = field.div(&horner(&field, &n, &x), &horner(&field, &d, &x));
                assert_eq!(image, y);
            }
        }
        if lift.add(&field, &n, &d) == LiftStatus::Stable {
            break;
        }
    }
    assert_eq!(lift.result(), Some(&f));
}
