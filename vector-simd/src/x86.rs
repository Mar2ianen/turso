//! x86-64 kernels. This module is the *only* place x86 SIMD
//! `unsafe` may live in this crate.
//!
//! Preconditions for every function (enforced by dispatch in
//! `lib.rs`, which only selects these backends after runtime
//! feature detection):
//! - `fp8_dot_avx2_128`: CPU supports AVX2 + FMA.
//! - `u8_i8_dot_avx2_128`: CPU supports AVX2 (FMA not strictly
//!   required by the maddubs sequence, but dispatch selects the
//!   AVX2 tier only when FMA is also present — keep it that way
//!   so tier selection stays a single check).

/// FP8×FP32 widening dot over exactly 128 elements.
///
/// # Safety
/// - Caller must guarantee AVX2+FMA (runtime-detected dispatch).
/// - `bytes`/`q` are fixed `[T; 128]` arrays: every load offset
///   below is `< 128` by construction of the loop bounds.
/// - Loads are unaligned (`loadu`/`loadl`): x86 permits them at
///   any byte alignment; slices may be misaligned in memory.
/// - Read-only access through shared references: no aliasing
///   hazards, no writes through pointers.
/// - Result is a normal f32 dot product (no integer overflow).
#[target_feature(enable = "avx2,fma")]
pub(crate) unsafe fn fp8_dot_avx2_128(bytes: &[u8; 128], q: &[f32; 128]) -> f32 {
    // SAFETY: see module/function contract above. All pointer
    // arithmetic stays within the 128-element arrays; intrinsic
    // loads are unaligned-safe on x86.
    unsafe {
        use std::arch::x86_64::*;
        let mut acc = _mm256_setzero_ps();
        for k in 0..16 {
            let b8 = _mm_loadl_epi64(bytes.as_ptr().add(k * 8).cast::<__m128i>());
            let bf = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(b8));
            let qf = _mm256_loadu_ps(q.as_ptr().add(k * 8));
            acc = _mm256_fmadd_ps(bf, qf, acc);
        }
        let mut buf = [0.0f32; 8];
        _mm256_storeu_ps(buf.as_mut_ptr(), acc);
        buf.iter().sum()
    }
}

/// u8×i8 dot over exactly 128 elements via PMADDUBSW/PMADDWD.
///
/// # Safety
/// - Caller must guarantee AVX2 (see above) and the
///   `QuantizedQuery8` invariant `|q| <= 63` for every element.
/// - Overflow: `_mm256_maddubs_epi16` computes pairwise
///   `a0*b0 + a1*b1` into *saturating* i16. With `a <= 255` and
///   `|b| <= 63` each pair is bounded by `2*255*63 = 32130`,
///   strictly below `i16::MAX = 32767`, so saturation can never
///   trigger. `_mm256_madd_epi16` then sums adjacent i16 pairs
///   (each `<= 64260` in magnitude, far below i32 range) and the
///   i32 accumulator over 128 elements is bounded by
///   `128 * 255 * 63 = 2,056,320`, far below `i32::MAX`.
/// - Loads are unaligned-safe; offsets bounded by array types.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn u8_i8_dot_avx2_128(bytes: &[u8; 128], q: &[i8; 128]) -> i32 {
    // SAFETY: see overflow argument above; fixed-size arrays
    // bound all offsets; features per dispatch contract.
    unsafe {
        use std::arch::x86_64::*;
        let mut acc = _mm256_setzero_si256();
        let ones = _mm256_set1_epi16(1);
        for base in (0..128).step_by(32) {
            let bv = _mm256_loadu_si256(bytes.as_ptr().add(base).cast::<__m256i>());
            let qv = _mm256_loadu_si256(q.as_ptr().add(base).cast::<__m256i>());
            let pairs = _mm256_maddubs_epi16(bv, qv);
            let quad = _mm256_madd_epi16(pairs, ones);
            acc = _mm256_add_epi32(acc, quad);
        }
        let mut buf = [0i32; 8];
        _mm256_storeu_si256(buf.as_mut_ptr().cast::<__m256i>(), acc);
        buf.iter().sum()
    }
}
