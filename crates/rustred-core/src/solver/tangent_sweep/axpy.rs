//! Row updates by a constant factor modulo a prime below `2^63`.
//!
//! The factor is the same for a whole row, so the quotient of every product is
//! found from a precomputed one (Shoup): with `q = floor(c 2^64 / p)`,
//! `s c - hi(s q) p` is below `2 p`. That takes one high and two low halves of
//! products instead of the two full products of a Montgomery multiplication.
//! The residues of the rows may be in any representation that is linear, in
//! particular Montgomery's, with the factor itself in the plain one.

/// Whether the vector code runs on this machine (`RUSTRED_REPLAY_SIMD=off`
/// forces the scalar code, as for the engine's kernel).
pub(super) fn vector() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        if matches!(
            std::env::var("RUSTRED_REPLAY_SIMD").as_deref(),
            Ok("off" | "0")
        ) {
            return false;
        }
        #[cfg(target_arch = "x86_64")]
        {
            std::is_x86_feature_detected!("avx512f") && std::is_x86_feature_detected!("avx512dq")
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            false
        }
    });
    *ON
}

/// `row[j] += factor source[j]`, or `row[j] = factor row[j]` without a source.
/// All entries and the factor are below the prime.
pub(super) fn update(
    prime: u64,
    row: &mut [u64],
    source: Option<&[u64]>,
    factor: u64,
    vector: bool,
) {
    debug_assert!(prime < 1 << 63 && factor < prime);
    let quotient = ((u128::from(factor) << 64) / u128::from(prime)) as u64;
    #[cfg(target_arch = "x86_64")]
    if vector && row.len() >= 8 {
        let done = row.len() / 8 * 8;
        if let Some(source) = source {
            assert!(source.len() >= row.len());
        }
        // SAFETY: the features were detected at run time; the pointers stay
        // within the first `done` entries of the slices, which do not alias.
        unsafe {
            x86::update(
                prime,
                &mut row[..done],
                source.map(|source| &source[..done]),
                factor,
                quotient,
            );
        }
        scalar(
            prime,
            &mut row[done..],
            source.map(|source| &source[done..]),
            factor,
            quotient,
        );
        return;
    }
    let _ = vector;
    scalar(prime, row, source, factor, quotient);
}

fn scalar(prime: u64, row: &mut [u64], source: Option<&[u64]>, factor: u64, quotient: u64) {
    let product = |value: u64| {
        let q = ((u128::from(value) * u128::from(quotient)) >> 64) as u64;
        let rest = value
            .wrapping_mul(factor)
            .wrapping_sub(q.wrapping_mul(prime));
        if rest >= prime { rest - prime } else { rest }
    };
    match source {
        Some(source) => {
            for (entry, &value) in row.iter_mut().zip(source) {
                let sum = *entry + product(value);
                *entry = if sum >= prime { sum - prime } else { sum };
            }
        }
        None => {
            for entry in row {
                *entry = product(*entry);
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    /// High halves of the products of eight lanes.
    #[inline]
    #[target_feature(enable = "avx512f,avx512dq")]
    fn high(a: __m512i, b: __m512i, b_hi: __m512i, mask: __m512i) -> __m512i {
        let a_hi = _mm512_srli_epi64::<32>(a);
        let p00 = _mm512_mul_epu32(a, b);
        let p01 = _mm512_mul_epu32(a, b_hi);
        let p10 = _mm512_mul_epu32(a_hi, b);
        let p11 = _mm512_mul_epu32(a_hi, b_hi);
        let mid = _mm512_add_epi64(
            _mm512_add_epi64(_mm512_srli_epi64::<32>(p00), _mm512_and_si512(p01, mask)),
            _mm512_and_si512(p10, mask),
        );
        _mm512_add_epi64(
            _mm512_add_epi64(p11, _mm512_srli_epi64::<32>(p01)),
            _mm512_add_epi64(_mm512_srli_epi64::<32>(p10), _mm512_srli_epi64::<32>(mid)),
        )
    }

    /// `r` or `r - p`, whichever is smaller (as unsigned numbers).
    #[inline]
    #[target_feature(enable = "avx512f")]
    fn reduced(r: __m512i, p: __m512i) -> __m512i {
        _mm512_min_epu64(r, _mm512_sub_epi64(r, p))
    }

    /// As `super::update`; the length is a multiple of eight.
    #[target_feature(enable = "avx512f,avx512dq")]
    pub(super) unsafe fn update(
        prime: u64,
        row: &mut [u64],
        source: Option<&[u64]>,
        factor: u64,
        quotient: u64,
    ) {
        let p = _mm512_set1_epi64(prime as i64);
        let c = _mm512_set1_epi64(factor as i64);
        let q = _mm512_set1_epi64(quotient as i64);
        let q_hi = _mm512_srli_epi64::<32>(q);
        let mask = _mm512_set1_epi64(0xffff_ffff);
        for j in (0..row.len()).step_by(8) {
            unsafe {
                let target = row.as_mut_ptr().add(j) as *mut __m512i;
                let from = match source {
                    Some(source) => source.as_ptr().add(j) as *const __m512i,
                    None => target as *const __m512i,
                };
                let value = _mm512_loadu_si512(from);
                let quotients = high(value, q, q_hi, mask);
                let product = reduced(
                    _mm512_sub_epi64(
                        _mm512_mullo_epi64(value, c),
                        _mm512_mullo_epi64(quotients, p),
                    ),
                    p,
                );
                let out = match source {
                    Some(_) => reduced(_mm512_add_epi64(_mm512_loadu_si512(target), product), p),
                    None => product,
                };
                _mm512_storeu_si512(target, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_are_the_products_modulo_the_prime() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for prime in [
            3u64,
            65_537,
            (1 << 61) - 1,
            4_611_686_018_427_387_847,
            9_223_372_036_854_775_783,
        ] {
            for length in [0usize, 1, 7, 8, 9, 64, 131] {
                let mut draw = |extreme: bool| {
                    let value = next() % prime;
                    if extreme {
                        prime - 1 - value % 2.min(prime - 1)
                    } else {
                        value
                    }
                };
                let row: Vec<u64> = (0..length).map(|j| draw(j % 3 == 0)).collect();
                let source: Vec<u64> = (0..length).map(|j| draw(j % 4 == 0)).collect();
                for factor in [0, 1, prime - 1, draw(false), draw(true)] {
                    for vector in [false, super::vector()] {
                        let mut own = row.clone();
                        update(prime, &mut own, Some(&source), factor, vector);
                        let mut scaled = row.clone();
                        update(prime, &mut scaled, None, factor, vector);
                        for j in 0..length {
                            let product = |value: u64| {
                                (u128::from(value) * u128::from(factor) % u128::from(prime)) as u64
                            };
                            let sum = (u128::from(row[j]) + u128::from(product(source[j])))
                                % u128::from(prime);
                            assert_eq!(u128::from(own[j]), sum);
                            assert_eq!(scaled[j], product(row[j]));
                        }
                    }
                }
            }
        }
    }
}
