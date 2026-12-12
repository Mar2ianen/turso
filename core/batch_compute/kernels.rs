//! Scalar oracles and SIMD kernels (AVX2, AVX-512, NEON, WASM-SIMD128) for batch f32 operations.
//!
//! Dispatch mirrors the Float8 kernel pattern: runtime feature
//! detection cached in a `OnceLock`, unaligned loads, scalar tails.
//! Count/mask results are exact; the f32 sum reassociates lanes and is
//! therefore tolerance-compared against the sequential oracle in tests.

#[cfg(any(
    all(target_arch = "x86_64", feature = "simd"),
    all(
        target_arch = "x86_64",
        feature = "avx512",
        any(nightly, avx512_unstable)
    ),
    all(target_arch = "aarch64", feature = "simd")
))]
use std::sync::OnceLock;

pub fn sum_scalar(data: &[f32]) -> f32 {
    data.iter().sum()
}

pub fn count_gt_scalar(data: &[f32], threshold: f32) -> usize {
    data.iter().filter(|x| **x > threshold).count()
}

/// Selection indices where `data[i] > threshold` (NaN compares false).
pub fn filter_gt_scalar(data: &[f32], threshold: f32) -> crate::alloc::Vec<u32> {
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

#[cfg(all(
    target_arch = "x86_64",
    feature = "avx512",
    any(nightly, avx512_unstable)
))]
fn avx512_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::is_x86_feature_detected!("avx512f") && std::is_x86_feature_detected!("avx512bw")
    })
}

#[cfg(all(target_arch = "aarch64", feature = "simd"))]
fn neon_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| std::arch::is_aarch64_feature_detected!("neon"))
}

// Compile-time guarantee: this path only exists when the target really
// has SIMD128; non-SIMD WASM engines reject the module at validation.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
fn simd128_available() -> bool {
    true
}

pub(crate) fn sum(data: &[f32]) -> f32 {
    #[cfg(all(
        target_arch = "x86_64",
        feature = "avx512",
        any(nightly, avx512_unstable)
    ))]
    {
        // SAFETY: availability checked above; kernel reads within
        // `data` using unaligned loads and a scalar tail.
        if avx512_available() {
            return unsafe { sum_avx512(data) };
        }
    }
    #[cfg(all(target_arch = "x86_64", feature = "simd"))]
    {
        // SAFETY: availability checked above.
        if avx2_available() {
            return unsafe { sum_avx2(data) };
        }
    }
    #[cfg(all(target_arch = "aarch64", feature = "simd"))]
    {
        // SAFETY: availability checked above.
        if neon_available() {
            return unsafe { sum_neon(data) };
        }
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        // SAFETY: compile-time target-feature guarantee (see simd128_available).
        if simd128_available() {
            return unsafe { sum_wasm(data) };
        }
    }
    sum_scalar(data)
}

pub(crate) fn count_gt(data: &[f32], threshold: f32) -> usize {
    #[cfg(all(
        target_arch = "x86_64",
        feature = "avx512",
        any(nightly, avx512_unstable)
    ))]
    {
        if avx512_available() {
            // SAFETY: availability checked above.
            return unsafe { count_gt_avx512(data, threshold) };
        }
    }
    #[cfg(all(target_arch = "x86_64", feature = "simd"))]
    {
        // SAFETY: availability checked above.
        if avx2_available() {
            return unsafe { count_gt_avx2(data, threshold) };
        }
    }
    #[cfg(all(target_arch = "aarch64", feature = "simd"))]
    {
        // SAFETY: availability checked above.
        if neon_available() {
            return unsafe { count_gt_neon(data, threshold) };
        }
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        // SAFETY: compile-time target-feature guarantee (see simd128_available).
        if simd128_available() {
            return unsafe { count_gt_wasm(data, threshold) };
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

#[cfg(all(
    target_arch = "x86_64",
    feature = "avx512",
    any(nightly, avx512_unstable)
))]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn sum_avx512(data: &[f32]) -> f32 {
    use std::arch::x86_64::*;

    unsafe fn hsum_ps512(v: __m512) -> f32 {
        let lo = _mm512_castps512_ps256(v);
        let hi = _mm512_extractf32x8_ps::<1>(v);
        let s = _mm256_add_ps(lo, hi);
        let s128 = _mm_add_ps(_mm256_castps256_ps128(s), _mm256_extractf128_ps(s, 1));
        let s = _mm_hadd_ps(s128, s128);
        let s = _mm_hadd_ps(s, s);
        _mm_cvtss_f32(s)
    }

    let n = data.len();
    let mut acc = _mm512_setzero_ps();
    let mut i = 0usize;
    while i + 16 <= n {
        acc = _mm512_add_ps(acc, _mm512_loadu_ps(data.as_ptr().add(i)));
        i += 16;
    }
    let mut total = hsum_ps512(acc);
    while i < n {
        total += data[i];
        i += 1;
    }
    total
}

#[cfg(all(
    target_arch = "x86_64",
    feature = "avx512",
    any(nightly, avx512_unstable)
))]
#[target_feature(enable = "avx512f,avx512bw")]
unsafe fn count_gt_avx512(data: &[f32], threshold: f32) -> usize {
    use std::arch::x86_64::*;

    let n = data.len();
    let thresh = _mm512_set1_ps(threshold);
    let mut count = 0usize;
    let mut i = 0usize;
    while i + 16 <= n {
        let v = _mm512_loadu_ps(data.as_ptr().add(i));
        let mask = _mm512_cmp_ps_mask(v, thresh, _CMP_GT_OQ);
        count += (mask as u32).count_ones() as usize;
        i += 16;
    }
    while i < n {
        if data[i] > threshold {
            count += 1;
        }
        i += 1;
    }
    count
}

#[cfg(all(target_arch = "aarch64", feature = "simd"))]
#[target_feature(enable = "neon")]
unsafe fn sum_neon(data: &[f32]) -> f32 {
    use std::arch::aarch64::*;

    let n = data.len();
    let mut acc0 = vdupq_n_f32(0.0);
    let mut acc1 = vdupq_n_f32(0.0);
    let mut i = 0usize;
    while i + 8 <= n {
        acc0 = vaddq_f32(acc0, vld1q_f32(data.as_ptr().add(i)));
        acc1 = vaddq_f32(acc1, vld1q_f32(data.as_ptr().add(i + 4)));
        i += 8;
    }
    if i + 4 <= n {
        acc0 = vaddq_f32(acc0, vld1q_f32(data.as_ptr().add(i)));
        i += 4;
    }
    let mut total = vaddvq_f32(vaddq_f32(acc0, acc1));
    while i < n {
        total += data[i];
        i += 1;
    }
    total
}

#[cfg(all(target_arch = "aarch64", feature = "simd"))]
#[target_feature(enable = "neon")]
unsafe fn count_gt_neon(data: &[f32], threshold: f32) -> usize {
    use std::arch::aarch64::*;

    let n = data.len();
    let thresh = vdupq_n_f32(threshold);
    let mut count = 0usize;
    let mut i = 0usize;
    while i + 4 <= n {
        let v = vld1q_f32(data.as_ptr().add(i));
        let mask = vcgtq_f32(v, thresh);
        // True lanes are 0xFFFFFFFF bytes; widen byte counts pairwise.
        let bytes = vreinterpretq_u8_u32(mask);
        // Pairwise-widening sums of the 0xFF mask bytes (not popcount).
        let u16s = vpaddlq_u8(bytes);
        let u32s = vpaddlq_u16(u16s);
        // Each true f32 lane contributes four 0xFF bytes (1020 total).
        count += vaddvq_u32(u32s) as usize / 1020;
        i += 4;
    }
    while i < n {
        if data[i] > threshold {
            count += 1;
        }
        i += 1;
    }
    count
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[target_feature(enable = "simd128")]
unsafe fn sum_wasm(data: &[f32]) -> f32 {
    use std::arch::wasm32::*;

    let n = data.len();
    let mut acc = f32x4_splat(0.0);
    let mut i = 0usize;
    while i + 4 <= n {
        acc = f32x4_add(acc, v128_load(data.as_ptr().add(i) as *const v128));
        i += 4;
    }
    let mut total = f32x4_extract_lane::<0>(acc)
        + f32x4_extract_lane::<1>(acc)
        + f32x4_extract_lane::<2>(acc)
        + f32x4_extract_lane::<3>(acc);
    while i < n {
        total += data[i];
        i += 1;
    }
    total
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[target_feature(enable = "simd128")]
unsafe fn count_gt_wasm(data: &[f32], threshold: f32) -> usize {
    use std::arch::wasm32::*;

    let n = data.len();
    let thresh = f32x4_splat(threshold);
    let mut count = 0usize;
    let mut i = 0usize;
    while i + 4 <= n {
        let v = v128_load(data.as_ptr().add(i) as *const v128);
        let mask = f32x4_gt(v, thresh);
        // Each true f32 lane contributes 4 set sign bits.
        count += (i8x16_bitmask(mask) as u32).count_ones() as usize / 4;
        i += 4;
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
