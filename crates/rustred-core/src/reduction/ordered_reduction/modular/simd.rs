//! Vectorised Montgomery arithmetic of the sampled replay across the points
//! of a batch (vk5l-physrun).
//!
//! The replay keeps every trace value as a row over the points of a batch
//! (structure of arrays); its four inner loops are `d = s·c` and `d += s·c`
//! with `c` a constant or a row. On x86-64 with AVX-512 F and DQ these run
//! eight points per instruction: the 64×64→128-bit product is built from four
//! 32×32→64 multiplies, Montgomery's `m = t·(−p⁻¹) mod 2⁶⁴` uses `vpmullq`,
//! and the result is reduced to `[0, p)`. On x86-64 with AVX2 but without
//! AVX-512 (EPYC 7742, Zen 2) the same Montgomery product runs four points per
//! 256-bit instruction (memlow3): AVX2 has no 64-bit low multiply
//! (`vpmullq` needs AVX-512 DQ + VL), so `m` is built from three 32×32→64
//! multiplies (`vpmuludq`), the reductions to `[0, p)` are branch-free
//! (`vblendvpd` on the sign of `u − p`, valid for p < 2⁶³), and two vectors are
//! processed per step. Montgomery reduction has a unique result in `[0, p)`,
//! so every element equals the scalar `Zp64` operation bit for bit (checked by
//! the tests). Primes must lie below 2⁶³ (the replay's primes lie in
//! [2⁶², 2⁶² + 2⁶¹ + 2⁵⁹)); larger primes take the scalar reference path.
//!
//! Without AVX-512 the default is a branch-free scalar Montgomery kernel
//! (u128 products, reductions by the sign of `u − p`): measured on the EPYC
//! 7742 (p55 trace, 1 to 16 batches at once) it costs 0.45-0.6 of Symbolica's
//! `Zp64` loop per op and point, whose data-dependent branches dominated, and
//! as much as or less than the AVX2 kernels, so these are opt-in
//! (`RUSTRED_REPLAY_SIMD=avx2`). `RUSTRED_REPLAY_SIMD=off` forces the scalar
//! reference (Symbolica's `Zp64` operations), `=mont` the branch-free kernel.
use symbolica::domains::RingOps;
use symbolica::domains::finite_field::{FiniteFieldCore, Zp64};

use super::field::Fe;

/// memlow3: the kernel family the replay's inner loops run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Path {
    /// Symbolica's `Zp64` operations, one point at a time (the reference).
    Scalar,
    /// Branch-free u128 Montgomery, one point at a time: the default
    /// without AVX-512, and the vector paths' tails.
    Montgomery,
    /// AVX2: four points per 256-bit vector, two vectors per step (opt-in:
    /// no faster than `Montgomery` on the EPYC 7742).
    Avx2,
    /// AVX-512 F + DQ: eight points per 512-bit vector.
    Avx512,
}

impl Path {
    /// The points the batch-width schedule keeps whole (`Schedule::width`):
    /// the AVX-512 packet (a 9-15-point batch pays a scalar tail at 3-4 times
    /// the vector cost), else 1. The AVX2 kernels' tails cost what their
    /// vectors do (measured), so their widths are not rounded (rounding a
    /// 139-point round of 16 lanes to 4-point multiples cost a second wave).
    pub(super) fn packet(self) -> usize {
        match self {
            Path::Scalar | Path::Montgomery | Path::Avx2 => 1,
            Path::Avx512 => 8,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Path::Scalar => "scalar",
            Path::Montgomery => "mont",
            Path::Avx2 => "avx2",
            Path::Avx512 => "avx512",
        }
    }

    /// Whether this machine can run the path.
    pub(super) fn supported(self) -> bool {
        let layout = std::mem::size_of::<Fe>() == 8 && std::mem::align_of::<Fe>() == 8;
        match self {
            Path::Scalar => true,
            Path::Montgomery => layout,
            #[cfg(target_arch = "x86_64")]
            Path::Avx2 => layout && std::is_x86_feature_detected!("avx2"),
            #[cfg(target_arch = "x86_64")]
            Path::Avx512 => {
                layout
                    && std::is_x86_feature_detected!("avx512f")
                    && std::is_x86_feature_detected!("avx512dq")
            }
            #[cfg(not(target_arch = "x86_64"))]
            Path::Avx2 | Path::Avx512 => false,
        }
    }
}

/// The path of this process: `RUSTRED_REPLAY_SIMD` (`off` / `0`, `mont`,
/// `avx2`, `avx512`; an unsupported request falls back to the detection),
/// else AVX-512 where the CPU has it, else the branch-free scalar kernel.
pub(super) fn path() -> Path {
    static PATH: std::sync::LazyLock<Path> = std::sync::LazyLock::new(|| {
        let requested = match std::env::var("RUSTRED_REPLAY_SIMD").as_deref() {
            Ok("off" | "0" | "scalar") => Some(Path::Scalar),
            Ok("mont") => Some(Path::Montgomery),
            Ok("avx2") => Some(Path::Avx2),
            Ok("avx512") => Some(Path::Avx512),
            _ => None,
        };
        let chosen = requested
            .filter(|path| path.supported())
            .or_else(|| {
                [Path::Avx512, Path::Montgomery]
                    .into_iter()
                    .find(|path| path.supported())
            })
            .unwrap_or(Path::Scalar);
        if std::env::var("RUSTRED_REPLAY_ROUND_LOG").is_ok_and(|v| v == "1") {
            eprintln!(
                "rustred replay: kernel path {} (schedule packet {}{})",
                chosen.name(),
                chosen.packet(),
                requested.map_or(String::new(), |r| format!(", requested {}", r.name())),
            );
        }
        chosen
    });
    *PATH
}

/// The Montgomery constants of one prime for the kernels.
#[derive(Clone, Copy)]
pub(super) struct Kernel {
    p: u64,
    /// `−p⁻¹ mod 2⁶⁴`.
    neg_inverse: u64,
    path: Path,
}

/// memlow3: the schedule packet of this process's path (8 with AVX-512,
/// else 1; see `Path::packet`). A batch narrower than a vector takes the
/// branch-free scalar kernel (`Kernel::apply`).
pub(super) fn packet_points() -> usize {
    path().packet()
}

impl Kernel {
    pub(super) fn new(field: &Zp64) -> Self {
        Self::with_path(field, path())
    }

    /// The kernel of `path` (tests and measurements; an unsupported path, or a
    /// prime from 2⁶³ up, runs the scalar reference).
    pub(super) fn with_path(field: &Zp64, path: Path) -> Self {
        let p = field.get_prime();
        // p⁻¹ mod 2⁶⁴ by Newton iteration (p odd).
        let mut inverse = p;
        for _ in 0..6 {
            inverse = inverse.wrapping_mul(2u64.wrapping_sub(p.wrapping_mul(inverse)));
        }
        let path = if path.supported() && p < (1 << 63) {
            path
        } else {
            Path::Scalar
        };
        Self {
            p,
            neg_inverse: inverse.wrapping_neg(),
            path,
        }
    }

    /// `destination[j] = source[j] · c[j]` (`c` a row) or `· c` (a constant),
    /// assigned or added.
    #[inline]
    pub(super) fn apply(
        &self,
        field: &Zp64,
        destination: &mut [Fe],
        source: &[Fe],
        coefficient: Coefficient<'_>,
        assign: bool,
    ) {
        if self.path == Path::Scalar {
            scalar(field, destination, source, coefficient, assign);
            return;
        }
        // SAFETY: Fe is a single u64 newtype (size and alignment checked by
        // `Path::supported`), the slices do not alias (distinct rows of the
        // replay) and the CPU features of the path were detected at run time.
        let (d, s) = unsafe {
            (
                std::slice::from_raw_parts_mut(
                    destination.as_mut_ptr() as *mut u64,
                    destination.len(),
                ),
                std::slice::from_raw_parts(source.as_ptr() as *const u64, source.len()),
            )
        };
        let row = match coefficient {
            Coefficient::Constant(_) => None,
            Coefficient::Row(c) => {
                Some(unsafe { std::slice::from_raw_parts(c.as_ptr() as *const u64, c.len()) })
            }
        };
        let constant = match coefficient {
            Coefficient::Constant(c) => unsafe { *(&c as *const Fe as *const u64) },
            Coefficient::Row(_) => 0,
        };
        match self.path {
            #[cfg(target_arch = "x86_64")]
            Path::Avx512 if d.len() >= 8 => unsafe {
                match row {
                    None => x86::apply_constant(self.p, self.neg_inverse, d, s, constant, assign),
                    Some(c) => x86::apply_row(self.p, self.neg_inverse, d, s, c, assign),
                }
            },
            #[cfg(target_arch = "x86_64")]
            Path::Avx2 if d.len() >= 4 => unsafe {
                match row {
                    None => avx2::apply_constant(self.p, self.neg_inverse, d, s, constant, assign),
                    Some(c) => avx2::apply_row(self.p, self.neg_inverse, d, s, c, assign),
                }
            },
            _ => montgomery(self.p, self.neg_inverse, d, s, row, constant, assign),
        }
    }
}

/// Branch-free u128 Montgomery product reduced to `[0, p)` (p < 2⁶³: the sum
/// `t + m·p` stays below 2¹²⁸ and `u < 2p`); equals `Zp64::mul` on Montgomery
/// forms.
#[inline(always)]
fn mont_mul_u64(a: u64, b: u64, p: u64, neg_inverse: u64) -> u64 {
    let t = a as u128 * b as u128;
    let m = (t as u64).wrapping_mul(neg_inverse);
    let u = ((t + m as u128 * p as u128) >> 64) as u64;
    let r = u.wrapping_sub(p);
    // u < p exactly when u − p wraps above 2⁶³ (u < 2p ≤ 2⁶⁴, p < 2⁶³).
    if (r as i64) < 0 { u } else { r }
}

/// `a + b` reduced to `[0, p)` without a branch (a, b < p < 2⁶³).
#[inline(always)]
fn add_u64(a: u64, b: u64, p: u64) -> u64 {
    let s = a + b;
    let r = s.wrapping_sub(p);
    if (r as i64) < 0 { s } else { r }
}

/// The scalar Montgomery kernel (the vector paths' tails, and `Path::Montgomery`).
#[inline]
fn montgomery(
    p: u64,
    neg_inverse: u64,
    d: &mut [u64],
    s: &[u64],
    row: Option<&[u64]>,
    constant: u64,
    assign: bool,
) {
    match (row, assign) {
        (None, true) => {
            for (d, &s) in d.iter_mut().zip(s) {
                *d = mont_mul_u64(s, constant, p, neg_inverse);
            }
        }
        (None, false) => {
            for (d, &s) in d.iter_mut().zip(s) {
                *d = add_u64(*d, mont_mul_u64(s, constant, p, neg_inverse), p);
            }
        }
        (Some(c), true) => {
            for ((d, &s), &c) in d.iter_mut().zip(s).zip(c) {
                *d = mont_mul_u64(s, c, p, neg_inverse);
            }
        }
        (Some(c), false) => {
            for ((d, &s), &c) in d.iter_mut().zip(s).zip(c) {
                *d = add_u64(*d, mont_mul_u64(s, c, p, neg_inverse), p);
            }
        }
    }
}

/// The coefficient of one replay operation.
#[derive(Clone, Copy)]
pub(super) enum Coefficient<'a> {
    Constant(Fe),
    Row(&'a [Fe]),
}

#[inline]
pub(super) fn scalar(
    field: &Zp64,
    destination: &mut [Fe],
    source: &[Fe],
    coefficient: Coefficient<'_>,
    assign: bool,
) {
    match (coefficient, assign) {
        (Coefficient::Constant(c), true) => {
            for (d, s) in destination.iter_mut().zip(source) {
                *d = field.mul(s, &c);
            }
        }
        (Coefficient::Constant(c), false) => {
            for (d, s) in destination.iter_mut().zip(source) {
                *d = field.add(&*d, &field.mul(s, &c));
            }
        }
        (Coefficient::Row(c), true) => {
            for ((d, s), c) in destination.iter_mut().zip(source).zip(c) {
                *d = field.mul(s, c);
            }
        }
        (Coefficient::Row(c), false) => {
            for ((d, s), c) in destination.iter_mut().zip(source).zip(c) {
                *d = field.add(&*d, &field.mul(s, c));
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    /// Montgomery product of eight lanes, reduced to `[0, p)`.
    #[inline]
    #[target_feature(enable = "avx512f,avx512dq")]
    fn mont_mul(
        a: __m512i,
        b: __m512i,
        p: __m512i,
        p_hi: __m512i,
        neg_inverse: __m512i,
    ) -> __m512i {
        let mask = _mm512_set1_epi64(0xffff_ffff);
        let a_hi = _mm512_srli_epi64::<32>(a);
        let b_hi = _mm512_srli_epi64::<32>(b);
        let p00 = _mm512_mul_epu32(a, b);
        let p01 = _mm512_mul_epu32(a, b_hi);
        let p10 = _mm512_mul_epu32(a_hi, b);
        let p11 = _mm512_mul_epu32(a_hi, b_hi);
        let mid = _mm512_add_epi64(
            _mm512_add_epi64(_mm512_srli_epi64::<32>(p00), _mm512_and_si512(p01, mask)),
            _mm512_and_si512(p10, mask),
        );
        let t_lo = _mm512_or_si512(_mm512_and_si512(p00, mask), _mm512_slli_epi64::<32>(mid));
        let t_hi = _mm512_add_epi64(
            _mm512_add_epi64(p11, _mm512_srli_epi64::<32>(p01)),
            _mm512_add_epi64(_mm512_srli_epi64::<32>(p10), _mm512_srli_epi64::<32>(mid)),
        );
        let m = _mm512_mullo_epi64(t_lo, neg_inverse);
        let m_hi = _mm512_srli_epi64::<32>(m);
        let q00 = _mm512_mul_epu32(m, p);
        let q01 = _mm512_mul_epu32(m, p_hi);
        let q10 = _mm512_mul_epu32(m_hi, p);
        let q11 = _mm512_mul_epu32(m_hi, p_hi);
        let qmid = _mm512_add_epi64(
            _mm512_add_epi64(_mm512_srli_epi64::<32>(q00), _mm512_and_si512(q01, mask)),
            _mm512_and_si512(q10, mask),
        );
        let mp_hi = _mm512_add_epi64(
            _mm512_add_epi64(q11, _mm512_srli_epi64::<32>(q01)),
            _mm512_add_epi64(_mm512_srli_epi64::<32>(q10), _mm512_srli_epi64::<32>(qmid)),
        );
        // t + m·p ≡ 0 mod 2⁶⁴: the low halves carry exactly when t_lo ≠ 0.
        let mut u = _mm512_add_epi64(t_hi, mp_hi);
        let carry = _mm512_test_epi64_mask(t_lo, t_lo);
        u = _mm512_mask_add_epi64(u, carry, u, _mm512_set1_epi64(1));
        let reduce = _mm512_cmpge_epu64_mask(u, p);
        _mm512_mask_sub_epi64(u, reduce, u, p)
    }

    #[inline]
    #[target_feature(enable = "avx512f")]
    fn add_mod(a: __m512i, b: __m512i, p: __m512i) -> __m512i {
        let r = _mm512_add_epi64(a, b);
        let reduce = _mm512_cmpge_epu64_mask(r, p);
        _mm512_mask_sub_epi64(r, reduce, r, p)
    }

    fn mont_mul_scalar(a: u64, b: u64, p: u64, neg_inverse: u64) -> u64 {
        let t = a as u128 * b as u128;
        let m = (t as u64).wrapping_mul(neg_inverse);
        let u = ((t + m as u128 * p as u128) >> 64) as u64;
        if u >= p { u - p } else { u }
    }

    fn add_scalar(a: u64, b: u64, p: u64) -> u64 {
        let r = a + b;
        if r >= p { r - p } else { r }
    }

    #[target_feature(enable = "avx512f,avx512dq")]
    pub(super) unsafe fn apply_constant(
        p: u64,
        neg_inverse: u64,
        d: &mut [u64],
        s: &[u64],
        c: u64,
        assign: bool,
    ) {
        let n = d.len().min(s.len());
        let pv = _mm512_set1_epi64(p as i64);
        let p_hi = _mm512_set1_epi64((p >> 32) as i64);
        let ni = _mm512_set1_epi64(neg_inverse as i64);
        let cv = _mm512_set1_epi64(c as i64);
        let mut j = 0;
        while j + 8 <= n {
            unsafe {
                let sv = _mm512_loadu_si512(s.as_ptr().add(j) as *const __m512i);
                let product = mont_mul(sv, cv, pv, p_hi, ni);
                let out = if assign {
                    product
                } else {
                    add_mod(
                        _mm512_loadu_si512(d.as_ptr().add(j) as *const __m512i),
                        product,
                        pv,
                    )
                };
                _mm512_storeu_si512(d.as_mut_ptr().add(j) as *mut __m512i, out);
            }
            j += 8;
        }
        while j < n {
            let product = mont_mul_scalar(s[j], c, p, neg_inverse);
            d[j] = if assign {
                product
            } else {
                add_scalar(d[j], product, p)
            };
            j += 1;
        }
    }

    #[target_feature(enable = "avx512f,avx512dq")]
    pub(super) unsafe fn apply_row(
        p: u64,
        neg_inverse: u64,
        d: &mut [u64],
        s: &[u64],
        c: &[u64],
        assign: bool,
    ) {
        let n = d.len().min(s.len()).min(c.len());
        let pv = _mm512_set1_epi64(p as i64);
        let p_hi = _mm512_set1_epi64((p >> 32) as i64);
        let ni = _mm512_set1_epi64(neg_inverse as i64);
        let mut j = 0;
        while j + 8 <= n {
            unsafe {
                let sv = _mm512_loadu_si512(s.as_ptr().add(j) as *const __m512i);
                let cv = _mm512_loadu_si512(c.as_ptr().add(j) as *const __m512i);
                let product = mont_mul(sv, cv, pv, p_hi, ni);
                let out = if assign {
                    product
                } else {
                    add_mod(
                        _mm512_loadu_si512(d.as_ptr().add(j) as *const __m512i),
                        product,
                        pv,
                    )
                };
                _mm512_storeu_si512(d.as_mut_ptr().add(j) as *mut __m512i, out);
            }
            j += 8;
        }
        while j < n {
            let product = mont_mul_scalar(s[j], c[j], p, neg_inverse);
            d[j] = if assign {
                product
            } else {
                add_scalar(d[j], product, p)
            };
            j += 1;
        }
    }
}

/// memlow3: the AVX2 kernels (four points per 256-bit vector).
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;

    /// `u` reduced from `[0, 2p)` to `[0, p)` without a branch: `u − p`
    /// unless that wraps, which (u < 2p ≤ 2⁶⁴, p < 2⁶³) sets its sign bit;
    /// `vblendvpd` takes the second operand where the mask's sign bit is set.
    #[inline]
    #[target_feature(enable = "avx,avx2")]
    fn reduce(u: __m256i, p: __m256i) -> __m256i {
        let r = _mm256_sub_epi64(u, p);
        _mm256_castpd_si256(_mm256_blendv_pd(
            _mm256_castsi256_pd(r),
            _mm256_castsi256_pd(u),
            _mm256_castsi256_pd(r),
        ))
    }

    /// Montgomery product of four lanes, reduced to `[0, p)`: `t = a·b` from
    /// four 32×32→64 products, `m = t mod 2⁶⁴ · (−p⁻¹) mod 2⁶⁴` from three,
    /// the high half of `m·p` from four, `u = (t + m·p) / 2⁶⁴`.
    #[inline]
    #[target_feature(enable = "avx,avx2")]
    fn mont_mul(
        a: __m256i,
        b: __m256i,
        p: __m256i,
        p_hi: __m256i,
        ni: __m256i,
        ni_hi: __m256i,
    ) -> __m256i {
        let mask = _mm256_set1_epi64x(0xffff_ffff);
        let a_hi = _mm256_srli_epi64::<32>(a);
        let b_hi = _mm256_srli_epi64::<32>(b);
        let p00 = _mm256_mul_epu32(a, b);
        let p01 = _mm256_mul_epu32(a, b_hi);
        let p10 = _mm256_mul_epu32(a_hi, b);
        let p11 = _mm256_mul_epu32(a_hi, b_hi);
        let mid = _mm256_add_epi64(
            _mm256_add_epi64(_mm256_srli_epi64::<32>(p00), _mm256_and_si256(p01, mask)),
            _mm256_and_si256(p10, mask),
        );
        let t_lo = _mm256_or_si256(_mm256_and_si256(p00, mask), _mm256_slli_epi64::<32>(mid));
        let t_hi = _mm256_add_epi64(
            _mm256_add_epi64(p11, _mm256_srli_epi64::<32>(p01)),
            _mm256_add_epi64(_mm256_srli_epi64::<32>(p10), _mm256_srli_epi64::<32>(mid)),
        );
        // m = t_lo · ni mod 2⁶⁴: the low product plus the two cross products
        // shifted by 32 (the high × high term is a multiple of 2⁶⁴).
        let t_lo_hi = _mm256_srli_epi64::<32>(t_lo);
        let cross = _mm256_add_epi64(_mm256_mul_epu32(t_lo, ni_hi), _mm256_mul_epu32(t_lo_hi, ni));
        let m = _mm256_add_epi64(_mm256_mul_epu32(t_lo, ni), _mm256_slli_epi64::<32>(cross));
        let m_hi = _mm256_srli_epi64::<32>(m);
        let q00 = _mm256_mul_epu32(m, p);
        let q01 = _mm256_mul_epu32(m, p_hi);
        let q10 = _mm256_mul_epu32(m_hi, p);
        let q11 = _mm256_mul_epu32(m_hi, p_hi);
        let qmid = _mm256_add_epi64(
            _mm256_add_epi64(_mm256_srli_epi64::<32>(q00), _mm256_and_si256(q01, mask)),
            _mm256_and_si256(q10, mask),
        );
        let mp_hi = _mm256_add_epi64(
            _mm256_add_epi64(q11, _mm256_srli_epi64::<32>(q01)),
            _mm256_add_epi64(_mm256_srli_epi64::<32>(q10), _mm256_srli_epi64::<32>(qmid)),
        );
        // t + m·p ≡ 0 mod 2⁶⁴: the low halves carry exactly when t_lo ≠ 0;
        // `1 + (t_lo == 0 ? −1 : 0)` is that carry.
        let zero_lo = _mm256_cmpeq_epi64(t_lo, _mm256_setzero_si256());
        let carry = _mm256_add_epi64(_mm256_set1_epi64x(1), zero_lo);
        let u = _mm256_add_epi64(_mm256_add_epi64(t_hi, mp_hi), carry);
        reduce(u, p)
    }

    #[inline]
    #[target_feature(enable = "avx,avx2")]
    fn add_mod(a: __m256i, b: __m256i, p: __m256i) -> __m256i {
        reduce(_mm256_add_epi64(a, b), p)
    }

    /// One packet of four points: `d = s·c` or `d += s·c`.
    #[inline]
    #[target_feature(enable = "avx,avx2")]
    unsafe fn packet(d: *mut u64, s: *const u64, c: __m256i, k: &[__m256i; 5], assign: bool) {
        unsafe {
            let sv = _mm256_loadu_si256(s as *const __m256i);
            let product = mont_mul(sv, c, k[0], k[1], k[2], k[3]);
            let out = if assign {
                product
            } else {
                add_mod(_mm256_loadu_si256(d as *const __m256i), product, k[0])
            };
            _mm256_storeu_si256(d as *mut __m256i, out);
        }
    }

    #[inline]
    #[target_feature(enable = "avx,avx2")]
    fn constants(p: u64, neg_inverse: u64) -> [__m256i; 5] {
        [
            _mm256_set1_epi64x(p as i64),
            _mm256_set1_epi64x((p >> 32) as i64),
            _mm256_set1_epi64x(neg_inverse as i64),
            _mm256_set1_epi64x((neg_inverse >> 32) as i64),
            _mm256_setzero_si256(),
        ]
    }

    #[target_feature(enable = "avx,avx2")]
    pub(super) unsafe fn apply_constant(
        p: u64,
        neg_inverse: u64,
        d: &mut [u64],
        s: &[u64],
        c: u64,
        assign: bool,
    ) {
        let n = d.len().min(s.len());
        let k = constants(p, neg_inverse);
        let cv = _mm256_set1_epi64x(c as i64);
        let mut j = 0;
        // Two independent vectors per step (latency of the multiply chain).
        while j + 8 <= n {
            unsafe {
                packet(d.as_mut_ptr().add(j), s.as_ptr().add(j), cv, &k, assign);
                packet(
                    d.as_mut_ptr().add(j + 4),
                    s.as_ptr().add(j + 4),
                    cv,
                    &k,
                    assign,
                );
            }
            j += 8;
        }
        if j + 4 <= n {
            unsafe { packet(d.as_mut_ptr().add(j), s.as_ptr().add(j), cv, &k, assign) };
            j += 4;
        }
        super::montgomery(p, neg_inverse, &mut d[j..n], &s[j..n], None, c, assign);
    }

    #[target_feature(enable = "avx,avx2")]
    pub(super) unsafe fn apply_row(
        p: u64,
        neg_inverse: u64,
        d: &mut [u64],
        s: &[u64],
        c: &[u64],
        assign: bool,
    ) {
        let n = d.len().min(s.len()).min(c.len());
        let k = constants(p, neg_inverse);
        let mut j = 0;
        while j + 8 <= n {
            unsafe {
                let c0 = _mm256_loadu_si256(c.as_ptr().add(j) as *const __m256i);
                let c1 = _mm256_loadu_si256(c.as_ptr().add(j + 4) as *const __m256i);
                packet(d.as_mut_ptr().add(j), s.as_ptr().add(j), c0, &k, assign);
                packet(
                    d.as_mut_ptr().add(j + 4),
                    s.as_ptr().add(j + 4),
                    c1,
                    &k,
                    assign,
                );
            }
            j += 8;
        }
        if j + 4 <= n {
            unsafe {
                let c0 = _mm256_loadu_si256(c.as_ptr().add(j) as *const __m256i);
                packet(d.as_mut_ptr().add(j), s.as_ptr().add(j), c0, &k, assign);
            }
            j += 4;
        }
        super::montgomery(
            p,
            neg_inverse,
            &mut d[j..n],
            &s[j..n],
            Some(&c[j..n]),
            0,
            assign,
        );
    }
}

#[cfg(test)]
mod tests {
    use rand::{Rng, SeedableRng, rngs::StdRng};
    use symbolica::domains::finite_field::FiniteFieldCore;

    use super::*;

    /// Every vector kernel equals the scalar Zp64 arithmetic bit for bit, for
    /// replay-size primes near 2⁶² and 2⁶³ - 25 and widths with tails.
    #[test]
    fn the_vector_kernels_equal_the_scalar_field_arithmetic() {
        let mut rng = StdRng::seed_from_u64(7);
        for prime in [
            4611686018427388039u64,
            6917529027641081903,
            9223372036854775783,
        ] {
            let field = Zp64::new(prime);
            let kernel = Kernel::new(&field);
            for width in [1usize, 7, 8, 9, 31, 64, 67, 128] {
                let element = |rng: &mut StdRng| field.to_element(rng.random_range(0..prime));
                let source: Vec<Fe> = (0..width).map(|_| element(&mut rng)).collect();
                let row: Vec<Fe> = (0..width).map(|_| element(&mut rng)).collect();
                let start: Vec<Fe> = (0..width).map(|_| element(&mut rng)).collect();
                let constant = element(&mut rng);
                for assign in [true, false] {
                    for coefficient in [Coefficient::Constant(constant), Coefficient::Row(&row)] {
                        let mut expected = start.clone();
                        scalar(&field, &mut expected, &source, coefficient, assign);
                        let mut got = start.clone();
                        kernel.apply(&field, &mut got, &source, coefficient, assign);
                        assert_eq!(got, expected, "prime {prime} width {width} assign {assign}");
                    }
                }
            }
        }
    }

    /// The largest prime below `bound` (Miller–Rabin with the first twelve
    /// prime bases, exact below 2⁶⁴).
    fn is_prime(n: u64) -> bool {
        if n < 4 {
            return n >= 2;
        }
        if n % 2 == 0 {
            return false;
        }
        let mulmod = |a: u64, b: u64| (a as u128 * b as u128 % n as u128) as u64;
        let powmod = |mut a: u64, mut e: u64| {
            let mut r = 1u64;
            while e > 0 {
                if e & 1 == 1 {
                    r = mulmod(r, a);
                }
                a = mulmod(a, a);
                e >>= 1;
            }
            r
        };
        let (mut d, mut s) = (n - 1, 0);
        while d % 2 == 0 {
            d /= 2;
            s += 1;
        }
        [2u64, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37]
            .iter()
            .all(|&a| {
                if a % n == 0 {
                    return true;
                }
                let mut x = powmod(a, d);
                if x == 1 || x == n - 1 {
                    return true;
                }
                for _ in 1..s {
                    x = mulmod(x, x);
                    if x == n - 1 {
                        return true;
                    }
                }
                false
            })
    }

    /// The largest prime below `bound`.
    fn prime_below(bound: u64) -> u64 {
        let mut n = bound - 1;
        while !is_prime(n) {
            n -= 1;
        }
        n
    }

    /// The smallest prime from `start` up.
    fn prime_from(start: u64) -> u64 {
        let mut n = start;
        while !is_prime(n) {
            n += 1;
        }
        n
    }

    #[test]
    fn the_test_primality_check_is_right_on_known_values() {
        assert!(is_prime(1_000_000_007) && is_prime(2) && is_prime(37));
        assert!(!is_prime(1_000_000_007 * 3) && !is_prime(561) && !is_prime(1));
        assert_eq!(prime_below(1 << 63), 9223372036854775783);
        assert_eq!(prime_below(1 << 62), (1 << 62) - 57);
    }

    /// memlow3: every kernel path the machine supports (AVX-512, AVX2, the
    /// branch-free scalar Montgomery) equals the reference `Zp64` arithmetic
    /// bit for bit: the replay's prime ranges (the first prime above 2⁶², the
    /// largest below the verification range's end 2⁶² + 2⁶¹ + 2⁵⁹, the t-adic
    /// base), the largest prime below 2⁶³ and a small prime; random elements
    /// and the edge values 0, 1, 2, p − 2 and p − 1 (as residues, then in
    /// Montgomery form) in the source, the coefficient and the destination;
    /// every width 1..=20 and wider ones with tails.
    #[test]
    fn every_kernel_path_equals_the_reference_arithmetic_on_random_and_edge_values() {
        let primes = [
            // the reconstruction stream's floor
            prime_from(1 << 62),
            prime_below((1 << 62) + (1 << 61) + (1 << 59)),
            prime_below((1 << 62) + (1 << 61) + (1 << 60)),
            prime_below(1 << 63),
            1_000_000_007,
        ];
        assert_eq!(primes[3], 9223372036854775783);
        let mut rng = StdRng::seed_from_u64(20261204);
        let paths: Vec<Path> = [Path::Montgomery, Path::Avx2, Path::Avx512]
            .into_iter()
            .filter(|path| path.supported())
            .collect();
        eprintln!("kernel paths tested on this machine: {paths:?}");
        assert!(paths.contains(&Path::Montgomery));
        let widths: Vec<usize> = (1..=20).chain([31, 32, 33, 64, 67, 128]).collect();
        for prime in primes {
            let field = Zp64::new(prime);
            let edges = [0, 1, 2, prime - 2, prime - 1];
            // random residues, one in four an edge value
            let element = |rng: &mut StdRng| {
                let value = if rng.random_range(0..4) == 0 {
                    edges[rng.random_range(0..edges.len())]
                } else {
                    rng.random_range(0..prime)
                };
                field.to_element(value)
            };
            for &path in &paths {
                let kernel = Kernel::with_path(&field, path);
                assert_eq!(kernel.path, path, "prime {prime} below 2^63 keeps {path:?}");
                for &width in &widths {
                    for _round in 0..20 {
                        let source: Vec<Fe> = (0..width).map(|_| element(&mut rng)).collect();
                        let row: Vec<Fe> = (0..width).map(|_| element(&mut rng)).collect();
                        let start: Vec<Fe> = (0..width).map(|_| element(&mut rng)).collect();
                        let constant = element(&mut rng);
                        for assign in [true, false] {
                            for coefficient in
                                [Coefficient::Constant(constant), Coefficient::Row(&row)]
                            {
                                let mut expected = start.clone();
                                scalar(&field, &mut expected, &source, coefficient, assign);
                                let mut got = start.clone();
                                kernel.apply(&field, &mut got, &source, coefficient, assign);
                                assert_eq!(
                                    got, expected,
                                    "{path:?} prime {prime} width {width} assign {assign}"
                                );
                            }
                        }
                    }
                }
                // Every triple of edge elements (source, coefficient,
                // destination): the edge residues in Montgomery form and the
                // edge values of the internal representation itself.
                let mut all: Vec<Fe> = edges.iter().map(|&v| field.to_element(v)).collect();
                // SAFETY: Fe is a u64 newtype (size and alignment 8, checked
                // by Path::supported for the paths under test); the values
                // lie in [0, p), the representation's range.
                all.extend(
                    edges
                        .iter()
                        .map(|&v| unsafe { std::mem::transmute::<u64, Fe>(v) }),
                );
                let width = 13;
                for &a in &all {
                    for &b in &all {
                        for &start in &all {
                            let source = vec![a; width];
                            let row = vec![b; width];
                            let init = vec![start; width];
                            for assign in [true, false] {
                                for coefficient in
                                    [Coefficient::Constant(b), Coefficient::Row(&row)]
                                {
                                    let mut expected = init.clone();
                                    scalar(&field, &mut expected, &source, coefficient, assign);
                                    let mut got = init.clone();
                                    kernel.apply(&field, &mut got, &source, coefficient, assign);
                                    assert_eq!(got, expected, "{path:?} prime {prime} edges");
                                }
                            }
                        }
                    }
                }
            }
            // A prime from 2⁶³ up runs the reference, whatever the request.
        }
        let big = Zp64::new(prime_below(u64::MAX));
        for path in [Path::Montgomery, Path::Avx2, Path::Avx512] {
            assert_eq!(Kernel::with_path(&big, path).path, Path::Scalar);
        }
    }

    /// memlow3: the process path follows the detection (or the request) and
    /// its packet is the schedule's (8 with AVX-512, else 1).
    #[test]
    fn the_process_path_is_supported_and_its_packet_is_the_schedules() {
        let path = path();
        assert!(path.supported());
        assert_eq!(packet_points(), path.packet());
        assert_eq!(
            [Path::Scalar, Path::Montgomery, Path::Avx2, Path::Avx512].map(Path::packet),
            [1, 1, 1, 8]
        );
    }
}
