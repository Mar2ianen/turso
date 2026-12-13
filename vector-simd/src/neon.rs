//! AArch64 NEON kernels. This module is the *only* place NEON
//! `unsafe` may live in this crate.
//!
//! Preconditions (enforced by dispatch in `lib.rs`): NEON was
//! detected at runtime on aarch64. `vfmaq_f32` additionally
//! needs the FMA feature; AArch64 mandates FEAT_FMA in the base
//! architecture profile, and rustc's `neon` target feature on
//! aarch64 includes it — dispatch still re-checks nothing here
//! beyond NEON itself, matching how the scalar fallback is
//! selected on other targets.

/// FP8×FP32 widening dot over exactly 128 elements.
///
/// # Safety
/// - Caller must guarantee NEON (runtime-detected dispatch).
/// - Fixed `[T; 128]` arrays bound every load offset.
/// - `vld1q_*` loads are unaligned-safe on AArch64 (normal
///   memory); slices may be misaligned in memory.
/// - Widening conversions are exact for u8 inputs (0..=255);
///   no overflow paths: u8 → u16 → u32 → f32 are all exact for
///   values ≤ 255 (f32 represents them exactly).
/// - Read-only access through shared references.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn fp8_dot_neon_128(bytes: &[u8; 128], q: &[f32; 128]) -> f32 {
    // SAFETY: see contract above. Offsets stay within the arrays;
    // widening chain is exact for u8 inputs.
    unsafe {
        use std::arch::aarch64::*;
        let mut acc0 = vdupq_n_f32(0.0);
        let mut acc1 = acc0;
        let mut acc2 = acc0;
        let mut acc3 = acc0;
        for chunk in 0..8 {
            let b = vld1q_u8(bytes.as_ptr().add(chunk * 16));
            let blo = vmovl_u8(vget_low_u8(b));
            let bhi = vmovl_u8(vget_high_u8(b));
            let f0 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(blo)));
            let f1 = vcvtq_f32_u32(vmovl_u16(vget_high_u16(blo)));
            let f2 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(bhi)));
            let f3 = vcvtq_f32_u32(vmovl_u16(vget_high_u16(bhi)));
            let qp = q.as_ptr().add(chunk * 16);
            acc0 = vfmaq_f32(acc0, f0, vld1q_f32(qp));
            acc1 = vfmaq_f32(acc1, f1, vld1q_f32(qp.add(4)));
            acc2 = vfmaq_f32(acc2, f2, vld1q_f32(qp.add(8)));
            acc3 = vfmaq_f32(acc3, f3, vld1q_f32(qp.add(12)));
        }
        (vaddvq_f32(acc0) + vaddvq_f32(acc1) + vaddvq_f32(acc2) + vaddvq_f32(acc3)) as f32
    }
}

/// u8×i8 dot over exactly 128 elements via widening multiply
/// (`vmull_s16` on 64-bit halves — the 128-bit widening forms
/// and UDOT/`vdotq_s32` are not stable in stdarch on the pinned
/// 1.88 toolchain, verified by probe).
///
/// # Safety
/// - Caller must guarantee NEON (runtime-detected dispatch).
/// - Overflow: u8 lanes widen to u16 (≤255, non-negative i16
///   after reinterpret), i8 lanes sign-extend to i16; the
///   widening multiply is exact (`|255 * -128| = 32,640` fits
///   i32 trivially), and i32 lane sums over 128 elements are
///   bounded by `128 * 255 * 128 = 4,177,920` — no overflow,
///   exact result for all i8 inputs (the ±63 invariant is not
///   required by this kernel).
/// - Loads are unaligned-safe; offsets bounded by array types.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn u8_i8_dot_neon_128(bytes: &[u8; 128], q: &[i8; 128]) -> i32 {
    // SAFETY: see overflow argument above.
    unsafe {
        use std::arch::aarch64::*;
        let mut acc0 = vdupq_n_s32(0);
        let mut acc1 = acc0;
        for chunk in 0..8 {
            let b = vld1q_u8(bytes.as_ptr().add(chunk * 16));
            let x = vld1q_s8(q.as_ptr().add(chunk * 16));
            let blo = vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(b)));
            let bhi = vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(b)));
            let xlo = vmovl_s8(vget_low_s8(x));
            let xhi = vmovl_s8(vget_high_s8(x));
            acc0 = vaddq_s32(acc0, vmull_s16(vget_low_s16(blo), vget_low_s16(xlo)));
            acc0 = vaddq_s32(acc0, vmull_s16(vget_high_s16(blo), vget_high_s16(xlo)));
            acc1 = vaddq_s32(acc1, vmull_s16(vget_low_s16(bhi), vget_low_s16(xhi)));
            acc1 = vaddq_s32(acc1, vmull_s16(vget_high_s16(bhi), vget_high_s16(xhi)));
        }
        vaddvq_s32(acc0) + vaddvq_s32(acc1)
    }
}
