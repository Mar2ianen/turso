//! wasm32 SIMD128 kernels. This module is the *only* place wasm
//! SIMD `unsafe` may live in this crate. It is compiled only
//! when the `simd128` target feature is enabled (dispatch in
//! `lib.rs` checks `cfg!(target_feature = "simd128")`); without
//! it, wasm targets use the scalar path.
//!
//! Lane pairing (both kernels): each 16-byte chunk forms four
//! i32x4 groups covering bytes [0..4], [4..8], [8..12],
//! [12..16] of the chunk, paired with the matching query
//! groups. (An earlier draft paired groups 0 and 3 only —
//! caught by independent review; the crate oracle tests cover
//! this on wasm targets.)

/// FP8×FP32 widening dot over exactly 128 elements.
///
/// # Safety
/// - Caller must guarantee the `simd128` target feature (this
///   module only compiles then; dispatch double-checks via cfg).
/// - Fixed `[T; 128]` arrays bound every load offset; `v128_load`
///   is unaligned-safe on wasm (loads may be unaligned).
/// - Widening chain u8 → i16 (zero-extend) → i32 (zero-extend)
///   → f32 is exact for values ≤ 255. No FMA in base SIMD128:
///   mul+add rounds twice — within the documented tolerance of
///   the scalar oracle contract (relative 1e-3 in tests); the
///   integer kernel below is exact.
#[target_feature(enable = "simd128")]
pub(crate) unsafe fn fp8_dot_wasm_128(bytes: &[u8; 128], q: &[f32; 128]) -> f32 {
    // SAFETY: see contract above. Offsets < 128 by loop bounds.
    unsafe {
        use std::arch::wasm32::*;
        let mut acc = f32x4_splat(0.0);
        for chunk in 0..8 {
            let b = v128_load(bytes.as_ptr().add(chunk * 16).cast());
            let blo = i16x8_extend_low_u8x16(b);
            let bhi = i16x8_extend_high_u8x16(b);
            let g0 = f32x4_convert_i32x4(i32x4_extend_low_u16x8(blo));
            let g1 = f32x4_convert_i32x4(i32x4_extend_high_u16x8(blo));
            let g2 = f32x4_convert_i32x4(i32x4_extend_low_u16x8(bhi));
            let g3 = f32x4_convert_i32x4(i32x4_extend_high_u16x8(bhi));
            let qp = q.as_ptr().add(chunk * 16);
            acc = f32x4_add(acc, f32x4_mul(g0, v128_load(qp.cast())));
            acc = f32x4_add(acc, f32x4_mul(g1, v128_load(qp.add(4).cast())));
            acc = f32x4_add(acc, f32x4_mul(g2, v128_load(qp.add(8).cast())));
            acc = f32x4_add(acc, f32x4_mul(g3, v128_load(qp.add(12).cast())));
        }
        f32x4_extract_lane::<0>(acc)
            + f32x4_extract_lane::<1>(acc)
            + f32x4_extract_lane::<2>(acc)
            + f32x4_extract_lane::<3>(acc)
    }
}

/// u8×i8 dot over exactly 128 elements via widening multiply.
///
/// # Safety
/// - Caller must guarantee the `simd128` target feature.
/// - Overflow: widening products are exact — each i32 lane sums
///   4 products per chunk (one per group) × 8 chunks, each
///   product `<= 255 * 128 = 32,640` in magnitude for arbitrary
///   i8, so lane totals stay below ~1.1M — no i32 overflow,
///   exact result for all i8 inputs.
/// - Loads unaligned-safe; offsets bounded by array types.
#[target_feature(enable = "simd128")]
pub(crate) unsafe fn u8_i8_dot_wasm_128(bytes: &[u8; 128], q: &[i8; 128]) -> i32 {
    // SAFETY: see overflow argument above.
    unsafe {
        use std::arch::wasm32::*;
        let mut acc = i32x4_splat(0);
        for chunk in 0..8 {
            let b = v128_load(bytes.as_ptr().add(chunk * 16).cast());
            let x = v128_load(q.as_ptr().add(chunk * 16).cast());
            let blo = i16x8_extend_low_u8x16(b);
            let bhi = i16x8_extend_high_u8x16(b);
            let xlo = i16x8_extend_low_i8x16(x);
            let xhi = i16x8_extend_high_i8x16(x);
            let p0 = i32x4_mul(i32x4_extend_low_u16x8(blo), i32x4_extend_low_i16x8(xlo));
            let p1 = i32x4_mul(i32x4_extend_high_u16x8(blo), i32x4_extend_high_i16x8(xlo));
            let p2 = i32x4_mul(i32x4_extend_low_u16x8(bhi), i32x4_extend_low_i16x8(xhi));
            let p3 = i32x4_mul(i32x4_extend_high_u16x8(bhi), i32x4_extend_high_i16x8(xhi));
            acc = i32x4_add(acc, i32x4_add(i32x4_add(p0, p1), i32x4_add(p2, p3)));
        }
        i32x4_extract_lane::<0>(acc)
            + i32x4_extract_lane::<1>(acc)
            + i32x4_extract_lane::<2>(acc)
            + i32x4_extract_lane::<3>(acc)
    }
}
