//! Scalar oracles and AVX2 kernels for batch f32 operations.
//!
//! Dispatch mirrors the Float8 kernel pattern: runtime feature
//! detection cached in a `OnceLock`, unaligned loads, scalar tails.
//! Count/mask results are exact; the f32 sum reassociates lanes and is
//! therefore tolerance-compared against the sequential oracle in tests.

#[cfg(all(target_arch = "x86_64", feature = "simd"))]
use std::sync::OnceLock;

pub(crate) fn sum_scalar(data: &[f32]) -> f32 {
    data.iter().sum()
}

pub(crate) fn count_gt_scalar(data: &[f32], threshold: f32) -> usize {
    data.iter().filter(|x| **x > threshold).count()
}

/// Selection indices where `data[i] > threshold` (NaN compares false).
pub(crate) fn filter_gt_scalar(data: &[f32], threshold: f32) -> crate::alloc::Vec<u32> {
    let mut out = crate::alloc::Vec::new();
    for (i, x) in data.iter().enumerate() {
        if *x > threshold {
            out.push(i as u32);
        }
    }
    out
}

#[cfg(all(target_arch = "x86_64", feature = "simd"))]
fn avx2_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| std::is_x86_feature_detected!("avx2"))
}

pub(crate) fn sum(data: &[f32]) -> f32 {
    #[cfg(all(target_arch = "x86_64", feature = "simd"))]
    {
        if avx2_available() {
            // SAFETY: availability checked above; kernel reads within
            // `data` using unaligned loads and a scalar tail.
            return unsafe { sum_avx2(data) };
        }
    }
    sum_scalar(data)
}

pub(crate) fn count_gt(data: &[f32], threshold: f32) -> usize {
    #[cfg(all(target_arch = "x86_64", feature = "simd"))]
    {
        if avx2_available() {
            // SAFETY: availability checked above; kernel reads within
            // `data` using unaligned loads and a scalar tail.
            return unsafe { count_gt_avx2(data, threshold) };
        }
    }
    count_gt_scalar(data, threshold)
}

#[cfg(all(target_arch = "x86_64", feature = "simd"))]
#[target_feature(enable = "avx2")]
unsafe fn sum_avx2(data: &[f32]) -> f32 {
    use std::arch::x86_64::*;

    unsafe fn hsum_ps(v: __m256) -> f32 {
        let lo = _mm256_castps256_ps128(v);
        let hi = _mm256_extractf128_ps(v, 1);
        let s = _mm_add_ps(lo, hi);
        let s = _mm_hadd_ps(s, s);
        let s = _mm_hadd_ps(s, s);
        _mm_cvtss_f32(s)
    }

    let n = data.len();
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 16 <= n {
        acc0 = _mm256_add_ps(acc0, _mm256_loadu_ps(data.as_ptr().add(i)));
        acc1 = _mm256_add_ps(acc1, _mm256_loadu_ps(data.as_ptr().add(i + 8)));
        i += 16;
    }
    if i + 8 <= n {
        acc0 = _mm256_add_ps(acc0, _mm256_loadu_ps(data.as_ptr().add(i)));
        i += 8;
    }
    let mut total = hsum_ps(_mm256_add_ps(acc0, acc1));
    while i < n {
        total += data[i];
        i += 1;
    }
    total
}

#[cfg(all(target_arch = "x86_64", feature = "simd"))]
#[target_feature(enable = "avx2")]
unsafe fn count_gt_avx2(data: &[f32], threshold: f32) -> usize {
    use std::arch::x86_64::*;

    let n = data.len();
    let thresh = _mm256_set1_ps(threshold);
    let mut count = 0usize;
    let mut i = 0usize;
    while i + 8 <= n {
        let v = _mm256_loadu_ps(data.as_ptr().add(i));
        let cmp = _mm256_cmp_ps(v, thresh, _CMP_GT_OQ);
        count += _mm256_movemask_ps(cmp).count_ones() as usize;
        i += 8;
    }
    while i < n {
        if data[i] > threshold {
            count += 1;
        }
        i += 1;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random(n: usize, seed: u64) -> Vec<f32> {
        let mut state = seed;
        (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                ((state >> 40) as f32 / (1u64 << 23) as f32) - 1.0
            })
            .collect()
    }

    #[test]
    fn kernels_match_scalar_on_length_sweep() {
        for n in [
            0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 100, 384, 1536,
        ] {
            let data = pseudo_random(n, 0x1234 + n as u64);
            let expected_sum = sum_scalar(&data);
            let got = sum(&data);
            let tol = 1e-4 * expected_sum.abs().max(1.0);
            assert!(
                (got - expected_sum).abs() <= tol,
                "n={n} sum {got} vs {expected_sum}"
            );
            assert_eq!(count_gt(&data, 0.25), count_gt_scalar(&data, 0.25), "n={n}");
            assert_eq!(
                filter_gt_scalar(&data, 0.25).len(),
                count_gt(&data, 0.25),
                "n={n}"
            );
        }
    }

    #[test]
    fn kernels_handle_nonfinite_and_empty() {
        assert_eq!(sum(&[]), 0.0);
        assert_eq!(count_gt(&[], 0.0), 0);
        let data = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.0];
        assert!(sum(&data).is_nan());
        assert_eq!(count_gt(&data, 0.0), 2, "NaN compares false; +inf counts");
        assert!(filter_gt_scalar(&data, 0.0).contains(&1));
        assert!(!filter_gt_scalar(&data, 0.0).contains(&0));
    }
}
