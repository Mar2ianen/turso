//! Dependency-free SIMD kernels for Turso vector search.
//!
//! # Safety boundary
//!
//! This crate is the production home of SIMD `unsafe` for the
//! vector kernels (legacy hand-written kernels remain in
//! `turso_core::vector::turboquant` as an A/B baseline until
//! review accepts this crate as the sole path). The public API
//! is entirely safe:
//!
//! - Specialized kernels take fixed-size arrays (`[u8; 128]`,
//!   `[f32; 128]`), so lengths are correct by construction.
//! - Generic kernels check lengths up front and fall back to
//!   scalar code; mismatched lengths zip to the shorter slice
//!   (documented semantics, never UB, never panic).
//! - The integer dot product's overflow safety is encoded in the
//!   [`QuantizedQuery8`] type: its invariant `|q| <= 63` is
//!   established by its constructors and cannot be violated by
//!   callers, which makes the `maddubs` i16-pair overflow
//!   impossible by construction (see `x86` module SAFETY notes).
//! - CPU feature detection runs once (`OnceLock`); SIMD entry
//!   points are only reachable after detection proves the tier.
//!
//! All `unsafe` is confined to the private `x86`, `neon` and
//! `wasm` modules, each block carrying a SAFETY comment covering
//! alignment, aliasing, bounds, required features and overflow.
//! Keep it that way: new kernels join through this crate.
//!
//! Backends: AVX2 (+FMA, x86-64), NEON
//! (aarch64), WASM SIMD128 (wasm32 with the `simd128` target
//! feature), and a scalar fallback used everywhere else. No
//! AVX-512 and AVX-VNNI are excluded: their intrinsics and
//! runtime detection are not stable on the pinned toolchain
//! (1.88; verified by probe — stable by 1.95), and the measured
//! stage-0 path is streaming-bound so wider vectors showed no
//! gain in the archmage A/B experiment either.

use std::sync::OnceLock;

/// CPU tier selected for this process (detected once).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Scalar,
    /// x86-64 AVX2 + FMA.
    Avx2,
    /// AArch64 NEON.
    Neon,
    /// wasm32 compiled with the `simd128` target feature.
    Wasm128,
}

fn detect() -> Backend {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            return Backend::Avx2;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("neon") {
            return Backend::Neon;
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        if cfg!(target_feature = "simd128") {
            return Backend::Wasm128;
        }
    }
    #[allow(unreachable_code)]
    Backend::Scalar
}

/// The detected backend for this process (computed once).
pub fn backend() -> Backend {
    static BACKEND: OnceLock<Backend> = OnceLock::new();
    *BACKEND.get_or_init(detect)
}

#[cfg(target_arch = "aarch64")]
mod neon;
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
mod wasm;
#[cfg(target_arch = "x86_64")]
mod x86;

/// A query segment quantized to i8 with every element in
/// `[-63, 63]`. The bound is the type's invariant: it is what
/// makes the saturating `maddubs` pairwise multiply-add in the
/// integer dot kernel overflow-proof (worst pair sum
/// `2 * 255 * 63 = 32130 < i16::MAX`). There is deliberately no
/// unchecked constructor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuantizedQuery8 {
    v: [i8; 128],
}

impl QuantizedQuery8 {
    /// Quantize `q[0..128]` (zero-padded when `q` is shorter)
    /// with scale `max|q| / 63` (scale 1.0 for an all-zero or
    /// empty input). Returns `None` when `q.len() > 128`.
    /// Every emitted element satisfies `|v| <= 63` by clamping.
    /// Non-finite lanes saturate (NaN → 0, ±Inf → ±63) and are
    /// excluded from the scale maximum; callers that must reject
    /// non-finite queries check before calling (the blockwise
    /// store does, via `StoreError::NonFiniteInput`).
    pub fn quantize_i8_63(q: &[f32]) -> Option<(Self, f64)> {
        if q.len() > 128 {
            return None;
        }
        // Finite-only maximum: NaN lanes are ignored by f32::max,
        // +-Inf lanes saturate after clamping. Ratio computed in
        // f64 so subnormal maxima do not underflow the scale to 0
        // in the division (the returned f64 scale stays exact).
        let mx = q
            .iter()
            .filter(|x| x.is_finite())
            .fold(0.0f64, |a, v| a.max((*v as f64).abs()));
        let scale = if mx > 0.0 { mx / 63.0 } else { 1.0 };
        let mut v = [0i8; 128];
        for (i, x) in q.iter().enumerate() {
            // NaN -> 0 via saturating cast after clamp passes NaN;
            // +-Inf -> +-63. |v| <= 63 always (the invariant).
            v[i] = (*x as f64 / scale).round().clamp(-63.0, 63.0) as i8;
        }
        Some((QuantizedQuery8 { v }, scale))
    }

    /// Wrap an existing array, checking the `|v| <= 63` invariant.
    /// (`-128` is rejected: range check, no `abs()` overflow.)
    pub fn try_from_i8(v: [i8; 128]) -> Option<Self> {
        if v.iter().any(|x| !(-63..=63).contains(x)) {
            return None;
        }
        Some(QuantizedQuery8 { v })
    }

    pub fn as_array(&self) -> &[i8; 128] {
        &self.v
    }

    pub fn as_slice(&self) -> &[i8] {
        &self.v
    }
}

// ---------------------------------------------------------------------------
// Scalar reference implementations (also the fallback path).
// ---------------------------------------------------------------------------

pub(crate) fn fp8_dot_scalar(bytes: &[u8], q: &[f32]) -> f32 {
    let mut acc = 0.0f32;
    for (b, x) in bytes.iter().zip(q.iter()) {
        acc += *b as f32 * x;
    }
    acc
}

pub(crate) fn u8_i8_dot_scalar(bytes: &[u8], q: &[i8]) -> i32 {
    let mut acc: i32 = 0;
    for (b, x) in bytes.iter().zip(q.iter()) {
        acc += *b as i32 * *x as i32;
    }
    acc
}

// ---------------------------------------------------------------------------
// Public kernels. Backend is resolved once (see `backend()`); the
// `_with` forms exist for tests and forced-dispatch checks.
// ---------------------------------------------------------------------------

/// FP8×FP32 dot over fixed 128-element arrays (specialized kernel).
pub fn fp8_dot_128(bytes: &[u8; 128], q: &[f32; 128]) -> f32 {
    fp8_dot_128_with(backend(), bytes, q)
}

/// FP8×FP32 dot over arbitrary-length slices. Semantics: zip to
/// the shorter slice (identical to the scalar oracle).
pub fn fp8_dot(bytes: &[u8], q: &[f32]) -> f32 {
    let n = bytes.len().min(q.len());
    let (bc, qc) = (&bytes[..n], &q[..n]);
    let mut sum = 0.0f32;
    let mut bch = bc.chunks_exact(128);
    let mut qch = qc.chunks_exact(128);
    for (b, x) in bch.by_ref().zip(qch.by_ref()) {
        let ba: &[u8; 128] = b.try_into().expect("chunk is 128");
        let qa: &[f32; 128] = x.try_into().expect("chunk is 128");
        sum += fp8_dot_128_with(backend(), ba, qa);
    }
    for (b, x) in bch.remainder().iter().zip(qch.remainder().iter()) {
        sum += *b as f32 * x;
    }
    sum
}

/// u8×i8 dot over fixed 128-element arrays. The query's type
/// invariant (`|q| <= 63`) is what licenses the saturating
/// pairwise multiply-add in SIMD backends; the result is exact
/// (bounded by `128 * 255 * 63 < i32::MAX`).
pub fn u8_i8_dot_128(bytes: &[u8; 128], q: &QuantizedQuery8) -> i32 {
    u8_i8_dot_128_with(backend(), bytes, q)
}

/// u8×i8 dot over arbitrary-length slices, zip-to-shorter
/// semantics. Accumulation is i64-wide internally (exact for
/// every physically realizable length; saturates only beyond
/// ~66k max-magnitude elements — see `u8_i8_dot_scalar_wide`).
/// No saturation assumptions on this path.
pub fn u8_i8_dot(bytes: &[u8], q: &[i8]) -> i32 {
    let n = bytes.len().min(q.len());
    u8_i8_dot_scalar_wide(&bytes[..n], &q[..n])
}

/// Wide-accumulation scalar dot (no i32 overflow for any length;
/// result saturates to i32 bounds only for absurd lengths
/// > ~66k elements, which the fixed-128 kernels never see).
pub(crate) fn u8_i8_dot_scalar_wide(bytes: &[u8], q: &[i8]) -> i32 {
    let mut acc: i64 = 0;
    for (b, x) in bytes.iter().zip(q.iter()) {
        acc += *b as i64 * *x as i64;
    }
    acc.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

/// Packed ADC block dot: sum over `coords` of
/// `table[c * levels + code_c]`, where codes are LSB-first packed
/// at `bits` per coordinate (`levels == 1 << bits`).
/// Returns `None` on any shape mismatch (wrong packed length,
/// wrong table length, bits == 0 or > 8) — never panics.
pub fn adc_block_dot(packed: &[u8], bits: u32, table: &[f32], coords: usize) -> Option<f32> {
    if bits == 0 || bits > 8 {
        return None;
    }
    let levels = 1usize << bits;
    if table.len() != coords.checked_mul(levels)? {
        return None;
    }
    let total_bits = coords.checked_mul(bits as usize)?;
    if packed.len() != total_bits.div_ceil(8) {
        return None;
    }
    let mut acc = 0.0f32;
    let mut bitpos = 0usize;
    for c in 0..coords {
        let byte = bitpos >> 3;
        let off = bitpos & 7;
        let mut v = (packed[byte] as u32 >> off) as usize;
        if off + bits as usize > 8 {
            // In-bounds by the length check above: bits never
            // extend past `total_bits` <= packed.len() * 8.
            v |= (packed[byte + 1] as u32).wrapping_shl((8 - off) as u32) as usize;
        }
        let idx = v & ((1usize << bits) - 1);
        acc += table[c * levels + idx];
        bitpos += bits as usize;
    }
    Some(acc)
}

pub(crate) fn fp8_dot_128_with(b: Backend, bytes: &[u8; 128], q: &[f32; 128]) -> f32 {
    match b {
        Backend::Scalar => fp8_dot_scalar(bytes, q),
        #[cfg(target_arch = "x86_64")]
        Backend::Avx2 => {
            // SAFETY: dispatch guarantees AVX2+FMA were detected
            // (see `detect`); fixed arrays bound every load.
            unsafe { x86::fp8_dot_avx2_128(bytes, q) }
        }
        #[cfg(target_arch = "aarch64")]
        Backend::Neon => {
            // SAFETY: dispatch guarantees NEON was detected.
            unsafe { neon::fp8_dot_neon_128(bytes, q) }
        }
        #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
        Backend::Wasm128 => {
            // SAFETY: compiled only with simd128 target feature.
            unsafe { wasm::fp8_dot_wasm_128(bytes, q) }
        }
        _ => fp8_dot_scalar(bytes, q),
    }
}

pub(crate) fn u8_i8_dot_128_with(b: Backend, bytes: &[u8; 128], q: &QuantizedQuery8) -> i32 {
    let q = q.as_array();
    match b {
        Backend::Scalar => u8_i8_dot_scalar(bytes, q),
        #[cfg(target_arch = "x86_64")]
        Backend::Avx2 => {
            // SAFETY: AVX2+FMA detected; caller-side invariant
            // |q| <= 63 (QuantizedQuery8) bounds maddubs pairs.
            unsafe { x86::u8_i8_dot_avx2_128(bytes, q) }
        }
        #[cfg(target_arch = "aarch64")]
        Backend::Neon => {
            // SAFETY: NEON detected; widening multiply is exact.
            unsafe { neon::u8_i8_dot_neon_128(bytes, q) }
        }
        #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
        Backend::Wasm128 => {
            // SAFETY: compiled only with simd128 target feature.
            unsafe { wasm::u8_i8_dot_wasm_128(bytes, q) }
        }
        _ => u8_i8_dot_scalar(bytes, q),
    }
}

/// Counters from a conformance run (see [`conformance_run`]).
#[derive(Debug, Default, Clone, Copy)]
pub struct ConformanceStats {
    pub iterations: u64,
    pub int_checks: u64,
    pub fp_checks: u64,
    pub exhaustive_checks: u64,
    pub scalar_count: u64,
    pub avx2_count: u64,
    pub neon_count: u64,
    pub wasm128_count: u64,
}

fn backend_slot(stats: &mut ConformanceStats, b: Backend) {
    match b {
        Backend::Scalar => stats.scalar_count += 1,
        Backend::Avx2 => stats.avx2_count += 1,
        Backend::Neon => stats.neon_count += 1,
        Backend::Wasm128 => stats.wasm128_count += 1,
    }
}

/// Backends available for forced dispatch on this target,
/// detected the same way production dispatch detects them.
pub fn conformance_backends() -> Vec<Backend> {
    let mut v = vec![Backend::Scalar];
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            v.push(Backend::Avx2);
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("neon") {
            v.push(Backend::Neon);
        }
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        v.push(Backend::Wasm128);
    }
    v
}

/// Deterministic differential conformance run against
/// independent i64 (integer) and f64 (float) oracles.
///
/// - `iterations` randomized 128-lane checks per kernel with
///   forced backend rotation (scalar + this target's SIMD
///   tier), extrema patterns every 4096 iterations, and
///   arbitrary-length/misaligned generic-dot checks every 997
///   iterations.
/// - When `exhaustive_pairs` is set, additionally runs the
///   full maddubs pair space: all (u8×u8) × (i8×i8 bounded
///   ±63) lane-0/1 pairs against every non-scalar backend
///   (256² × 127² checks per backend), rest lanes zero.
///
/// Panics on the first mismatch with full context. The same
/// code path backs the unit tests (native) and the
/// `conformance` example (NEON under QEMU, WASM under Node).
pub fn conformance_run(seed: u64, iterations: u64, exhaustive_pairs: bool) -> ConformanceStats {
    let backends = conformance_backends();
    let mut stats = ConformanceStats::default();
    let mut state = seed | 1;
    let mut next_u64 = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut bytes = [0u8; 128];
    let mut qf = [0f32; 128];
    let mut qi = [0i8; 128];
    for it in 0..iterations {
        // Fill arrays word-at-a-time from the PRNG stream.
        for chunk in bytes.chunks_exact_mut(8) {
            chunk.copy_from_slice(&next_u64().to_le_bytes());
        }
        for chunk in qf.chunks_exact_mut(16) {
            for slot in chunk.iter_mut() {
                let w = next_u64();
                *slot = ((w >> 11) as f64 / (1u64 << 53) as f64) as f32 * 4.0 - 2.0;
            }
        }
        for chunk in qi.chunks_exact_mut(8) {
            let mut w = next_u64();
            for slot in chunk.iter_mut() {
                *slot = (w % 127) as i8 - 63;
                w /= 127;
            }
        }
        if it % 4096 == 4095 {
            // Extrema pattern: saturating worst cases.
            bytes = [255u8; 128];
            for (i, v) in qi.iter_mut().enumerate() {
                *v = if i % 2 == 0 { 63 } else { -63 };
            }
        }
        let backend = backends[(it as usize) % backends.len()];
        backend_slot(&mut stats, backend);
        let expect_i: i64 = bytes
            .iter()
            .zip(qi.iter())
            .map(|(b, x)| *b as i64 * *x as i64)
            .sum();
        let qq = QuantizedQuery8::try_from_i8(qi).expect("generated query is bounded");
        let got_i = u8_i8_dot_128_with(backend, &bytes, &qq) as i64;
        assert_eq!(
            got_i, expect_i,
            "int dot mismatch it={it} backend={backend:?}"
        );
        stats.int_checks += 1;
        let mut expect_f: f64 = 0.0;
        let mut sum_abs: f64 = 0.0;
        for (b, x) in bytes.iter().zip(qf.iter()) {
            let t = *b as f64 * *x as f64;
            expect_f += t;
            sum_abs += t.abs();
        }
        let got_f = fp8_dot_128_with(backend, &bytes, &qf) as f64;
        // f32 sequential/FMA error scales with Σ|terms| under
        // cancellation, not with |Σ terms|; lane bugs produce
        // errors on the Σ|terms| scale too. 1e-4·Σ|t| is ~10×
        // above the f32 error bound (~128·2^-24·Σ|t|) yet far
        // below any real lane/sign/tail defect.
        let tol = 1e-4 * sum_abs.max(1.0);
        assert!(
            (got_f - expect_f).abs() <= tol,
            "fp dot mismatch it={it} backend={backend:?} got={got_f} expect={expect_f}"
        );
        stats.fp_checks += 1;
        if it % 997 == 0 {
            // Arbitrary length + misalignment vs wide oracle.
            let len = [0usize, 1, 17, 63, 127, 129, 255, 256][((it / 997) as usize) % 8];
            let off = [0usize, 1, 3, 7][((it / 997) as usize) % 4];
            let mut raw_b = [0u8; 264];
            let mut raw_q = [0f32; 264];
            let mut raw_qi = [0i8; 264];
            for (i, slot) in raw_b.iter_mut().enumerate() {
                *slot = bytes[i % 128];
            }
            for (i, slot) in raw_q.iter_mut().enumerate() {
                *slot = qf[i % 128];
            }
            for (i, slot) in raw_qi.iter_mut().enumerate() {
                *slot = qi[i % 128];
            }
            let b = &raw_b[off..off + len];
            let q = &raw_q[off..off + len];
            let mut expect: f64 = 0.0;
            let mut sum_abs2: f64 = 0.0;
            for (x, y) in b.iter().zip(q.iter()) {
                let t = *x as f64 * *y as f64;
                expect += t;
                sum_abs2 += t.abs();
            }
            let got = fp8_dot(b, q) as f64;
            assert!(
                (got - expect).abs() <= 1e-4 * sum_abs2.max(1.0),
                "fp8_dot len={len} off={off} got={got} expect={expect}"
            );
            let expect_i2: i64 = b
                .iter()
                .zip(raw_qi[off..off + len].iter())
                .map(|(x, y)| *x as i64 * *y as i64)
                .sum();
            assert_eq!(
                u8_i8_dot(b, &raw_qi[off..off + len]) as i64,
                expect_i2,
                "u8_i8_dot len={len} off={off}"
            );
            stats.int_checks += 1;
            stats.fp_checks += 1;
        }
        stats.iterations += 1;
    }
    if exhaustive_pairs {
        for backend in backends.iter().copied() {
            if backend == Backend::Scalar {
                continue;
            }
            let mut a_bytes = [0u8; 128];
            let mut a_q = [0i8; 128];
            for b0 in -63i32..=63 {
                for b1 in -63i32..=63 {
                    a_q[0] = b0 as i8;
                    a_q[1] = b1 as i8;
                    let qq = QuantizedQuery8::try_from_i8(a_q).expect("bounded pair");
                    for a0 in 0u32..=255 {
                        a_bytes[0] = a0 as u8;
                        for a1 in 0u32..=255 {
                            a_bytes[1] = a1 as u8;
                            let expect = a0 as i32 * b0 + a1 as i32 * b1;
                            let got = u8_i8_dot_128_with(backend, &a_bytes, &qq);
                            assert_eq!(
                                got, expect,
                                "maddubs pair a=({a0},{a1}) b=({b0},{b1}) backend={backend:?}"
                            );
                            stats.exhaustive_checks += 1;
                        }
                    }
                }
            }
            backend_slot(&mut stats, backend);
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    // Deterministic PRNG (no external deps in this crate).
    struct Lcg(u64);
    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 11
        }
        fn next_f32(&mut self) -> f32 {
            (self.next_u64() as f64 / (1u64 << 53) as f64) as f32 * 4.0 - 2.0
        }
        fn next_byte(&mut self) -> u8 {
            (self.next_u64() & 0xff) as u8
        }
        fn next_i8_bounded(&mut self) -> i8 {
            (self.next_u64() % 127) as i8 - 63
        }
    }

    fn oracle_fp8(bytes: &[u8], q: &[f32]) -> f64 {
        bytes
            .iter()
            .zip(q.iter())
            .map(|(b, x)| *b as f64 * *x as f64)
            .sum()
    }

    fn oracle_int(bytes: &[u8], q: &[i8]) -> i64 {
        bytes
            .iter()
            .zip(q.iter())
            .map(|(b, x)| *b as i64 * *x as i64)
            .sum()
    }

    /// Backends to force in tests on this target.
    fn forced_backends() -> Vec<Backend> {
        let mut v = vec![Backend::Scalar];
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
                v.push(Backend::Avx2);
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            if std::arch::is_aarch64_feature_detected!("neon") {
                v.push(Backend::Neon);
            }
        }
        #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
        {
            v.push(Backend::Wasm128);
        }
        v
    }

    #[test]
    fn kernels_match_oracle_all_backends() {
        let mut rng = Lcg(12345);
        for _round in 0..16 {
            let bytes: Vec<u8> = (0..128).map(|_| rng.next_byte()).collect();
            let q: Vec<f32> = (0..128).map(|_| rng.next_f32()).collect();
            let ba: &[u8; 128] = bytes.as_slice().try_into().unwrap();
            let qa: &[f32; 128] = q.as_slice().try_into().unwrap();
            let expect_f = oracle_fp8(ba, qa);
            let qi: Vec<i8> = (0..128).map(|_| rng.next_i8_bounded()).collect();
            let qia: &[i8; 128] = qi.as_slice().try_into().unwrap();
            let expect_i = oracle_int(ba, qia);
            for b in forced_backends() {
                let got_f = fp8_dot_128_with(b, ba, qa) as f64;
                let tol = 1e-3 * expect_f.abs().max(1.0);
                assert!(
                    (got_f - expect_f).abs() <= tol,
                    "{b:?} fp8 {got_f} vs {expect_f}"
                );
                let qq = QuantizedQuery8::try_from_i8(*qia).expect("test generators are bounded");
                let got_i = u8_i8_dot_128_with(b, ba, &qq) as i64;
                assert_eq!(got_i, expect_i, "{b:?} int dot");
            }
        }
    }

    #[test]
    fn generic_dots_arbitrary_lengths_and_misalignment() {
        let mut rng = Lcg(999);
        // Backing stores with odd offsets to misalign slices.
        let mut raw_b = vec![0u8; 1024];
        let mut raw_q = vec![0.0f32; 1024];
        for x in raw_b.iter_mut() {
            *x = rng.next_byte();
        }
        for x in raw_q.iter_mut() {
            *x = rng.next_f32();
        }
        for len in [
            0usize, 1, 7, 8, 15, 16, 17, 31, 32, 63, 64, 100, 127, 129, 255, 256, 300,
        ] {
            for off in [0usize, 1, 3, 7] {
                let bytes = &raw_b[off..off + len];
                let q = &raw_q[off..off + len];
                let expect = oracle_fp8(bytes, q);
                let got = fp8_dot(bytes, q) as f64;
                let tol = 1e-3 * expect.abs().max(1.0);
                assert!((got - expect).abs() <= tol, "len={len} off={off}");
            }
        }
        // Zip-to-shorter semantics.
        let bytes = &raw_b[..100];
        let q = &raw_q[..37];
        let expect = oracle_fp8(bytes, q);
        let got = fp8_dot(bytes, q) as f64;
        assert!((got - expect).abs() <= 1e-3 * expect.abs().max(1.0));
        // Generic int dot (any i8, exact).
        let raw_qi: Vec<i8> = (0..512)
            .map(|_| (rng.next_u64() % 256) as u8 as i8)
            .collect();
        for len in [0usize, 5, 128, 129, 300] {
            let expect = oracle_int(&raw_b[..len], &raw_qi[..len]);
            assert_eq!(u8_i8_dot(&raw_b[..len], &raw_qi[..len]) as i64, expect);
        }
    }

    #[test]
    fn maddubs_saturation_worst_cases() {
        // Pair sums at the bound: exactly 2*255*63 = 32130 must not
        // saturate; negative mirror too. Exact i32 equality.
        let cases: Vec<(Vec<u8>, Vec<i8>)> = vec![
            (vec![255u8; 128], vec![63i8; 128]),
            (vec![255u8; 128], vec![-63i8; 128]),
            (
                vec![255u8; 128],
                (0..128)
                    .map(|i| if i % 2 == 0 { 63 } else { -63 })
                    .collect(),
            ),
            (vec![0u8; 128], vec![63i8; 128]),
        ];
        for (bytes, q) in &cases {
            let ba: &[u8; 128] = bytes.as_slice().try_into().unwrap();
            let qa: &[i8; 128] = q.as_slice().try_into().unwrap();
            let expect = oracle_int(ba, qa);
            for b in forced_backends() {
                let qq = QuantizedQuery8::try_from_i8(*qa).expect("saturation cases are bounded");
                assert_eq!(
                    u8_i8_dot_128_with(b, ba, &qq) as i64,
                    expect,
                    "{b:?} saturation case"
                );
            }
        }
    }

    #[test]
    fn quantized_query_invariant() {
        // try_from_i8 rejects out-of-bound values (the type-level
        // guarantee the maddubs path relies on).
        let mut v = [0i8; 128];
        v[10] = 64;
        assert!(QuantizedQuery8::try_from_i8(v).is_none());
        // -128 is the abs-overflow case: must reject, not wrap.
        v[10] = -128;
        assert!(QuantizedQuery8::try_from_i8(v).is_none());
        v[10] = 127;
        assert!(QuantizedQuery8::try_from_i8(v).is_none());
        v[10] = -64;
        assert!(QuantizedQuery8::try_from_i8(v).is_none());
        v[10] = 63;
        v[11] = -63;
        assert!(QuantizedQuery8::try_from_i8(v).is_some());
        // quantize: bound respected, scale sane, overlong rejected.
        let q: Vec<f32> = (0..128).map(|i| (i as f32 - 64.0) * 13.5).collect();
        let (quant, scale) = QuantizedQuery8::quantize_i8_63(&q).unwrap();
        assert!(quant.as_slice().iter().all(|x| x.abs() <= 63));
        assert!(scale > 0.0);
        assert!(QuantizedQuery8::quantize_i8_63(&[0.0f32; 129]).is_none());
        let (z, zs) = QuantizedQuery8::quantize_i8_63(&[]).unwrap();
        assert_eq!(zs, 1.0);
        assert!(z.as_slice().iter().all(|x| *x == 0));
    }

    #[test]
    fn adc_block_dot_checked() {
        // Hand-built packed 4-bit codes: coords 8, codes 0..8.
        let codes: Vec<u8> = (0..8).collect();
        let packed_len = (8usize * 4).div_ceil(8);
        let mut packed = vec![0u8; packed_len];
        for (i, &c) in codes.iter().enumerate() {
            for b in 0..4 {
                if (c >> b) & 1 == 1 {
                    let bit = i * 4 + b;
                    packed[bit / 8] |= 1 << (bit % 8);
                }
            }
        }
        let table: Vec<f32> = (0..8 * 16).map(|i| i as f32 * 0.5).collect();
        let expect: f32 = codes
            .iter()
            .enumerate()
            .map(|(c, &code)| table[c * 16 + code as usize])
            .sum();
        assert_eq!(adc_block_dot(&packed, 4, &table, 8), Some(expect));
        // Malformed shapes -> None (never panic).
        assert_eq!(adc_block_dot(&packed, 4, &table[..10], 8), None);
        assert_eq!(adc_block_dot(&packed[..2], 4, &table, 8), None);
        assert_eq!(adc_block_dot(&packed, 0, &table, 8), None);
        assert_eq!(adc_block_dot(&packed, 9, &table, 8), None);
        assert_eq!(adc_block_dot(&[], 4, &[], 0), Some(0.0));
    }

    #[test]
    fn backend_detection_matches_capabilities() {
        let b = backend();
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
                assert!(matches!(b, Backend::Avx2));
            } else {
                assert_eq!(b, Backend::Scalar);
            }
        }
        #[cfg(not(any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "wasm32"
        )))]
        {
            assert_eq!(b, Backend::Scalar);
        }
    }

    #[test]
    /// Miri-targeted scalar/safe-surface exercise: the parts of
    /// the crate Miri can actually execute (SIMD intrinsics are
    /// unsupported by Miri and detected-off there). Exercises
    /// the scalar fallbacks, the QuantizedQuery8 invariant
    /// constructors, generic zip semantics, and adc_block_dot
    /// bounds checking under the UB checker, incl. adversarial
    /// (wrong-length) inputs that must error, never UB/panic.
    #[test]
    fn miri_scalar_and_safe_paths() {
        let mut rng = Lcg(0x1111_2222_3333_4444);
        for len in [0usize, 1, 17, 63, 127, 128, 129, 300] {
            let bytes: Vec<u8> = (0..len).map(|_| rng.next_byte()).collect();
            let q: Vec<f32> = (0..len).map(|_| rng.next_f32()).collect();
            let expect = oracle_fp8(&bytes, &q);
            let got = fp8_dot_scalar(&bytes, &q) as f64;
            assert!((got - expect).abs() <= 1e-3 * expect.abs().max(1.0));
            let qi: Vec<i8> = (0..len).map(|_| rng.next_i8_bounded()).collect();
            assert_eq!(
                u8_i8_dot_scalar_wide(&bytes, &qi) as i64,
                oracle_int(&bytes, &qi)
            );
            // Generic dispatch must agree with scalar on this target.
            let got_g = fp8_dot(&bytes, &q) as f64;
            assert!((got_g - expect).abs() <= 1e-3 * expect.abs().max(1.0));
        }
        // Invariant constructors incl. the -128 abs-overflow case.
        let mut v = [0i8; 128];
        v[0] = -128;
        assert!(QuantizedQuery8::try_from_i8(v).is_none());
        v[0] = 64;
        assert!(QuantizedQuery8::try_from_i8(v).is_none());
        v[0] = -63;
        assert!(QuantizedQuery8::try_from_i8(v).is_some());
        let (quant, scale) =
            QuantizedQuery8::quantize_i8_63(&[f32::NAN, f32::INFINITY, -2.5, 0.0]).unwrap();
        assert_eq!(quant.as_slice()[0], 0);
        assert_eq!(quant.as_slice()[1], 63);
        assert!(scale > 0.0);
        // adc_block_dot malformed shapes must return None, not panic/UB.
        assert_eq!(adc_block_dot(&[0xff], 4, &[0.0f32; 8], 8), None);
        assert_eq!(adc_block_dot(&[0xff; 4], 9, &[0.0f32; 8], 1), None);
        assert_eq!(adc_block_dot(&[], 0, &[], 0), None);
    }

    fn conformance_fuzz_scaled() {
        let stats = conformance_run(0xC0FF_EE12_3456_789A, 50_000, false);
        assert_eq!(stats.iterations, 50_000);
        assert!(stats.int_checks >= 50_000);
        assert!(stats.fp_checks >= 50_000);
    }

    #[test]
    #[ignore = "long-running: 10M-iteration differential fuzz vs i64/f64 oracles"]
    fn conformance_fuzz_10m() {
        let stats = conformance_run(0x5EED_0010_0000_0001, 10_000_000, false);
        eprintln!(
            "CONFORMANCE fuzz10m stats={stats:?} backend={:?}",
            backend()
        );
    }

    #[test]
    #[ignore = "long-running: exhaustive maddubs pairs 256^2 x 127^2 per SIMD backend"]
    fn conformance_exhaustive_maddubs() {
        let mut stats = conformance_run(1, 0, true);
        stats.iterations = 0;
        eprintln!(
            "CONFORMANCE exhaustive stats={stats:?} backend={:?}",
            backend()
        );
    }

    #[test]
    fn nonfinite_policy_matches_f64_oracle() {
        // IEEE semantics must agree with the f64 oracle:
        // NaN lane -> NaN result; Inf * 0 byte -> NaN;
        // Inf * positive byte -> signed Inf.
        let mut bytes = [1u8; 128];
        let mut q = [0.5f32; 128];
        q[3] = f32::NAN;
        for b in forced_backends() {
            let got = fp8_dot_128_with(b, &bytes, &q);
            assert!(got.is_nan(), "{b:?} NaN lane must propagate");
        }
        q[3] = f32::INFINITY;
        bytes[3] = 0;
        for b in forced_backends() {
            let got = fp8_dot_128_with(b, &bytes, &q);
            assert!(got.is_nan(), "{b:?} Inf*0 must be NaN");
        }
        bytes[3] = 2;
        q[3] = f32::NEG_INFINITY;
        for b in forced_backends() {
            let got = fp8_dot_128_with(b, &bytes, &q);
            assert_eq!(got, f32::NEG_INFINITY, "{b:?} -Inf*2 must be -Inf");
        }
        // quantize_i8_63 nonfinite policy: NaN->0, ±Inf->∓63 bound.
        let (quant, _) =
            QuantizedQuery8::quantize_i8_63(&[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.0])
                .unwrap();
        let v = quant.as_slice();
        assert_eq!(v[0], 0);
        assert_eq!(v[1], 63);
        assert_eq!(v[2], -63);
    }
}

// ---------------------------------------------------------------------------
// Kani proofs (feature `kani-verifier` is dev-only; these run
// only under `cargo kani test`, never in normal builds).
// ---------------------------------------------------------------------------

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// The type invariant: anything `try_from_i8` accepts has
    /// every lane in [-63, 63] — the precondition that licenses
    /// the maddubs kernel (no i16 pair overflow, see below).
    #[kani::proof]
    fn try_from_i8_invariant() {
        let v: [i8; 128] = kani::any();
        if let Some(q) = QuantizedQuery8::try_from_i8(v) {
            for x in q.as_slice() {
                assert!((-63..=63).contains(x));
            }
        }
    }

    /// quantize_i8_63 output invariant for arbitrary float
    /// inputs (incl. NaN/Inf bit patterns): every emitted lane
    /// is in [-63, 63] (NaN maps to 0 by the saturating cast).
    #[kani::proof]
    fn quantize_output_invariant() {
        let v: [f32; 8] = kani::any();
        if let Some((q, _scale)) = QuantizedQuery8::quantize_i8_63(&v) {
            for x in q.as_slice() {
                assert!((-63..=63).contains(x));
            }
        }
    }

    /// Maddubs pair bound: for u8 lanes and |q| <= 63 lanes, the
    /// pairwise product sum fits i16 exactly, so the saturating
    /// pmaddubsw can never saturate. (Worst cases: 2*255*63 =
    /// 32130 <= 32767 and -32130 >= -32768.)
    #[kani::proof]
    fn maddubs_pair_bound() {
        let a0: u8 = kani::any();
        let a1: u8 = kani::any();
        let b0: i8 = kani::any();
        let b1: i8 = kani::any();
        kani::assume((-63..=63).contains(&b0));
        kani::assume((-63..=63).contains(&b1));
        let s = a0 as i32 * b0 as i32 + a1 as i32 * b1 as i32;
        assert!(s >= i16::MIN as i32 && s <= i16::MAX as i32);
    }

    /// The 128-lane wide dot is exact in i32 for bounded
    /// queries: |sum| <= 128*255*63 = 2,057,280 < i32::MAX, and
    /// the wide scalar accumulation agrees with the i64 oracle.
    #[kani::proof]
    fn int_dot_128_bound() {
        let bytes: [u8; 128] = kani::any();
        let q: [i8; 128] = kani::any();
        kani::assume(q.iter().all(|x| (-63..=63).contains(x)));
        let qq = QuantizedQuery8::try_from_i8(q).expect("bounded by assumption");
        let got = u8_i8_dot_scalar_wide(&bytes, qq.as_slice());
        let expect: i64 = bytes
            .iter()
            .zip(qq.as_slice().iter())
            .map(|(b, x)| *b as i64 * *x as i64)
            .sum();
        assert_eq!(got as i64, expect);
        assert!(expect.abs() <= 128 * 255 * 63);
    }
}
