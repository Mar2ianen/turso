//! Integer kernels for Float8 (quantized) vectors.
//!
//! A Float8 vector stores one u8 per dimension plus `alpha`/`shift`
//! dequantization parameters. Cosine and dot distances, and L2 via
//! expansion, only need five integer statistics over the quantized
//! bytes: `sum(q1)`, `sum(q2)`, `sum(q1^2)`, `sum(q2^2)`, `sum(q1*q2)`.
//! Computing them exactly in u64 avoids per-element float work and lets
//! the AVX2 path produce bit-identical results to the scalar oracle:
//! widening u8->u16 and pairwise `madd` accumulate in i32 lanes that are
//! flushed to u64 after every 32-element chunk (chunk maxima are far
//! below i32 overflow), so no rounding or overflow behaviour can differ.

#[cfg(all(target_arch = "x86_64", feature = "simd"))]
use std::sync::OnceLock;

/// `(sum1, sum2, sumsq1, sumsq2, dot)` over quantized bytes.
pub type F8Stats = (u64, u64, u64, u64, u64);

pub fn f8_stats_scalar(q1: &[u8], q2: &[u8]) -> F8Stats {
    let (mut sum1, mut sum2, mut sumsq1, mut sumsq2, mut dot) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for (&a, &b) in q1.iter().zip(q2.iter()) {
        let (a, b) = (a as u64, b as u64);
        sum1 += a;
        sum2 += b;
        sumsq1 += a * a;
        sumsq2 += b * b;
        dot += a * b;
    }
    (sum1, sum2, sumsq1, sumsq2, dot)
}

#[cfg(all(target_arch = "x86_64", feature = "simd"))]
fn avx2_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| std::is_x86_feature_detected!("avx2"))
}

/// Compute Float8 statistics, using AVX2 when available at runtime
/// (x86_64 with the `simd` feature) and the scalar oracle otherwise.
/// NEON/WASM stay on the scalar oracle for now behind this signature.
pub fn f8_stats(q1: &[u8], q2: &[u8]) -> F8Stats {
    #[cfg(all(target_arch = "x86_64", feature = "simd"))]
    {
        if avx2_available() {
            // SAFETY: availability was just checked with the runtime
            // feature detection above; the kernel only reads within the
            // two slices using unaligned loads.
            return unsafe { f8_stats_avx2(q1, q2) };
        }
    }
    f8_stats_scalar(q1, q2)
}

#[cfg(all(target_arch = "x86_64", feature = "simd"))]
#[target_feature(enable = "avx2")]
unsafe fn f8_stats_avx2(q1: &[u8], q2: &[u8]) -> F8Stats {
    use std::arch::x86_64::*;

    unsafe fn hsum_i32x8(v: __m256i) -> u64 {
        let lo = _mm256_castsi256_si128(v);
        let hi = _mm256_extracti128_si256(v, 1);
        let s = _mm_add_epi32(lo, hi);
        let s = _mm_hadd_epi32(s, s);
        let s = _mm_hadd_epi32(s, s);
        _mm_cvtsi128_si32(s) as u32 as u64
    }

    let n = q1.len().min(q2.len());
    let (mut sum1, mut sum2, mut sumsq1, mut sumsq2, mut dot) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let ones = _mm256_set1_epi16(1);
    let mut i = 0usize;
    while i + 32 <= n {
        let (mut a_sum1, mut a_sum2, mut a_sumsq1, mut a_sumsq2, mut a_dot) = (
            _mm256_setzero_si256(),
            _mm256_setzero_si256(),
            _mm256_setzero_si256(),
            _mm256_setzero_si256(),
            _mm256_setzero_si256(),
        );
        for half in 0..2 {
            let a1 = _mm256_cvtepu8_epi16(_mm_loadu_si128(
                q1.as_ptr().add(i + 16 * half) as *const __m128i
            ));
            let a2 = _mm256_cvtepu8_epi16(_mm_loadu_si128(
                q2.as_ptr().add(i + 16 * half) as *const __m128i
            ));
            a_sum1 = _mm256_add_epi32(a_sum1, _mm256_madd_epi16(a1, ones));
            a_sum2 = _mm256_add_epi32(a_sum2, _mm256_madd_epi16(a2, ones));
            a_sumsq1 = _mm256_add_epi32(a_sumsq1, _mm256_madd_epi16(a1, a1));
            a_sumsq2 = _mm256_add_epi32(a_sumsq2, _mm256_madd_epi16(a2, a2));
            a_dot = _mm256_add_epi32(a_dot, _mm256_madd_epi16(a1, a2));
        }
        sum1 += hsum_i32x8(a_sum1);
        sum2 += hsum_i32x8(a_sum2);
        sumsq1 += hsum_i32x8(a_sumsq1);
        sumsq2 += hsum_i32x8(a_sumsq2);
        dot += hsum_i32x8(a_dot);
        i += 32;
    }
    while i < n {
        let (a, b) = (q1[i] as u64, q2[i] as u64);
        sum1 += a;
        sum2 += b;
        sumsq1 += a * a;
        sumsq2 += b * b;
        dot += a * b;
        i += 1;
    }
    (sum1, sum2, sumsq1, sumsq2, dot)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random_bytes(n: usize, seed: u64) -> Vec<u8> {
        let mut state = seed;
        (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect()
    }

    #[test]
    fn f8_stats_matches_scalar_exactly() {
        for dims in [
            0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 100, 384, 512, 1536,
        ] {
            let q1 = pseudo_random_bytes(dims, 0x1234_5678_9abc_def0 ^ dims as u64);
            let q2 = pseudo_random_bytes(dims, 0x0fed_cba9_8765_4321 ^ dims as u64);
            assert_eq!(f8_stats(&q1, &q2), f8_stats_scalar(&q1, &q2), "dims={dims}");
        }
    }

    #[test]
    fn f8_stats_edge_values() {
        let zeros = vec![0u8; 100];
        let maxes = vec![255u8; 100];
        assert_eq!(f8_stats(&zeros, &maxes), f8_stats_scalar(&zeros, &maxes));
        assert_eq!(
            f8_stats(&maxes, &maxes),
            (
                255 * 100,
                255 * 100,
                255 * 255 * 100,
                255 * 255 * 100,
                255 * 255 * 100
            )
        );
    }

    #[test]
    fn f8_stats_huge_dims_exact() {
        for dims in [4096usize, 65536] {
            let q1 = vec![255u8; dims];
            let q2 = pseudo_random_bytes(dims, 7);
            assert_eq!(f8_stats(&q1, &q2), f8_stats_scalar(&q1, &q2), "dims={dims}");
        }
    }

    #[test]
    fn f8_stats_unaligned_offsets() {
        let buf1 = pseudo_random_bytes(103, 42);
        let buf2 = pseudo_random_bytes(103, 99);
        for offset in 1..4 {
            assert_eq!(
                f8_stats(&buf1[offset..offset + 100], &buf2[offset..offset + 100]),
                f8_stats_scalar(&buf1[offset..offset + 100], &buf2[offset..offset + 100]),
                "offset={offset}"
            );
        }
    }
}
