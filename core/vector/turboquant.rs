//! TurboQuant-style quantization (T07 slice 1, experimental).
//!
//! Two-stage scheme after Zandieh et al., arXiv:2504.19874, adapted
//! independently (no KV-cache format is used or copied): rotate the
//! vector with a seeded orthogonal transform, scalar-quantize each
//! rotated coordinate (scaled by `sqrt(d)/||x||`) with a Lloyd-Max
//! codebook for the rotated-coordinate Beta marginal, and optionally
//! store a 1-bit QJL sign block of the residual so inner-product
//! estimates are unbiased. Runtime-only and unwired: no `VectorType`
//! variant, no persistence, no SQL surface in this slice.
//!
//! Determinism: rotations come from an in-module SplitMix64-seeded
//! xoshiro256** stream (frozen by `FORMAT_VERSION`), codebooks are
//! derived by a fixed-grid Lloyd-Max solver in f64, and all loops use
//! fixed order scalar arithmetic, so encoded bytes are reproducible
//! on the same platform/libm for the same (dims, config, input).
//! Cross-platform byte identity is not claimed: Box-Muller and grid
//! transcendentals may differ at ulp level across libms.

use crate::alloc::Vec;

pub const FORMAT_VERSION: u16 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurboQuantMode {
    /// All bits in the MSE stage; inner products are biased.
    Mse,
    /// `bits - 1` MSE bits plus a 1-bit QJL residual block; the inner
    /// product estimator is unbiased.
    InnerProduct,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RotationKind {
    Dense,
    Hadamard,
}

#[derive(Clone, Copy, Debug)]
pub struct TurboQuantConfig {
    /// Total bits per coordinate including the QJL bit in IP mode.
    pub bits: u8,
    pub mode: TurboQuantMode,
    pub seed: u64,
    pub rotation: RotationKind,
}

impl Default for TurboQuantConfig {
    fn default() -> Self {
        Self {
            bits: 4,
            mode: TurboQuantMode::InnerProduct,
            seed: 0,
            rotation: RotationKind::Hadamard,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurboQuantError {
    InvalidDims,
    InvalidBits,
    NonFiniteInput,
    DimensionMismatch,
}

impl std::fmt::Display for TurboQuantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDims => write!(f, "turboquant requires dims >= 8"),
            Self::InvalidBits => write!(f, "turboquant bits must be 2, 3, or 4"),
            Self::NonFiniteInput => write!(f, "turboquant input must be finite"),
            Self::DimensionMismatch => write!(f, "turboquant dimension mismatch"),
        }
    }
}

impl std::error::Error for TurboQuantError {}

type TurboResult<T> = std::result::Result<T, TurboQuantError>;

/// SplitMix64-seeded xoshiro256** with Box-Muller gaussians.
struct Rng {
    s: [u64; 4],
    spare: Option<f64>,
}

impl Rng {
    fn new(seed: u64) -> Self {
        let mut state = seed ^ (FORMAT_VERSION as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut next = move || {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        Self {
            s: [next(), next(), next(), next()],
            spare: None,
        }
    }

    fn next_u64(&mut self) -> u64 {
        let result = (self.s[1].wrapping_mul(5)).rotate_left(7).wrapping_mul(9);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / (1u64 << 53) as f64)
    }

    fn next_gaussian(&mut self) -> f64 {
        if let Some(spare) = self.spare.take() {
            return spare;
        }
        let u1 = 1.0 - self.next_f64();
        let u2 = self.next_f64();
        let r = (-2.0 * u1.ln()).sqrt();
        let theta = 2.0 * std::f64::consts::PI * u2;
        self.spare = Some(r * theta.sin());
        r * theta.cos()
    }
}

#[derive(Debug)]
enum Rotation {
    Dense { matrix: Vec<f32>, dims: usize },
    Hadamard { signs: Vec<f32>, padded: usize },
}

impl Rotation {
    fn padded_dims(&self, dims: usize) -> usize {
        match self {
            Rotation::Dense { .. } => dims,
            Rotation::Hadamard { padded, .. } => *padded,
        }
    }

    fn apply(&self, x: &[f32], out: &mut Vec<f32>) {
        match self {
            Rotation::Dense { matrix, dims } => {
                out.clear();
                out.resize(*dims, 0.0);
                for i in 0..*dims {
                    let mut acc = 0.0f32;
                    for j in 0..*dims {
                        acc += matrix[i * dims + j] * x[j];
                    }
                    out[i] = acc;
                }
            }
            Rotation::Hadamard { signs, padded } => {
                out.clear();
                out.resize(*padded, 0.0);
                for i in 0..x.len() {
                    out[i] = x[i] * signs[i];
                }
                fwht(out);
                let scale = 1.0 / (*padded as f32).sqrt();
                out.iter_mut().for_each(|v| *v *= scale);
            }
        }
    }

    fn apply_inverse(&self, y: &[f32], out: &mut Vec<f32>, dims: usize) {
        match self {
            Rotation::Dense { matrix, dims: d } => {
                out.clear();
                out.resize(*d, 0.0);
                for j in 0..*d {
                    let mut acc = 0.0f32;
                    for i in 0..*d {
                        acc += matrix[i * d + j] * y[i];
                    }
                    out[j] = acc;
                }
                out.truncate(dims);
            }
            Rotation::Hadamard { signs, padded } => {
                out.clear();
                out.extend_from_slice(&y[..*padded]);
                fwht(out);
                let scale = 1.0 / (*padded as f32).sqrt();
                for i in 0..*padded {
                    out[i] = out[i] * scale * signs[i];
                }
                out.truncate(dims);
            }
        }
    }
}

fn fwht(data: &mut [f32]) {
    let n = data.len();
    let mut len = 1;
    while len < n {
        for chunk in data.chunks_mut(len * 2) {
            for i in 0..len {
                let u = chunk[i];
                let v = chunk[i + len];
                chunk[i] = u + v;
                chunk[i + len] = u - v;
            }
        }
        len *= 2;
    }
}

fn next_pow2(n: usize) -> usize {
    n.next_power_of_two()
}

/// Orthogonal dense rotation from a Gaussian matrix via modified
/// Gram-Schmidt (twice), stored row-major as f32.
fn dense_rotation(dims: usize, seed: u64) -> Rotation {
    let mut rng = Rng::new(seed ^ 0xd1ce);
    // Columns of the Gaussian matrix, orthogonalized in place.
    let mut cols: Vec<Vec<f64>> = vec![vec![0.0; dims]; dims];
    for col in cols.iter_mut() {
        for v in col.iter_mut() {
            *v = rng.next_gaussian();
        }
    }
    for i in 0..dims {
        for _ in 0..2 {
            for j in 0..i {
                let dot: f64 = cols[i].iter().zip(&cols[j]).map(|(a, b)| a * b).sum();
                for k in 0..dims {
                    cols[i][k] -= dot * cols[j][k];
                }
            }
        }
        let norm = cols[i].iter().map(|v| v * v).sum::<f64>().sqrt();
        if norm > 0.0 {
            cols[i].iter_mut().for_each(|v| *v /= norm);
        }
    }
    let mut matrix = vec![0.0f32; dims * dims];
    for j in 0..dims {
        for i in 0..dims {
            matrix[i * dims + j] = cols[j][i] as f32;
        }
    }
    Rotation::Dense { matrix, dims }
}

fn hadamard_rotation(dims: usize, seed: u64) -> Rotation {
    let padded = next_pow2(dims);
    let mut rng = Rng::new(seed ^ 0xbad5);
    let signs: Vec<f32> = (0..padded)
        .map(|_| if rng.next_u64() & 1 == 0 { 1.0 } else { -1.0 })
        .collect();
    Rotation::Hadamard { signs, padded }
}

/// Lloyd-Max codebook for the scaled rotated-coordinate marginal
/// `p(u) proportional to (1-(u/sqrt(D))^2)^((D-3)/2)` on (-sqrt(D), sqrt(D)),
/// solved on a fixed f64 grid (deterministic, no copied tables).
fn build_codebook(padded_dims: usize, bits: u8) -> Vec<f64> {
    let levels = 1usize << bits;
    let sqrt_d = (padded_dims as f64).sqrt();
    const GRID: usize = 16384;
    let mut us = vec![0.0f64; GRID];
    let mut weights = vec![0.0f64; GRID];
    let exponent = ((padded_dims as f64) - 3.0) / 2.0;
    for (i, (u, w)) in us.iter_mut().zip(weights.iter_mut()).enumerate() {
        let x = -1.0 + (i as f64 + 0.5) * (2.0 / GRID as f64);
        *u = x * sqrt_d;
        let base = (1.0 - x * x).max(0.0);
        *w = if base > 0.0 {
            (exponent * base.ln()).exp()
        } else {
            0.0
        };
    }
    // Initial centroids at probability quantiles.
    let total: f64 = weights.iter().sum();
    let mut centroids = vec![0.0f64; levels];
    let mut acc = 0.0f64;
    let mut level = 0usize;
    for (u, w) in us.iter().zip(weights.iter()) {
        acc += *w;
        while level < levels && acc >= total * ((level as f64 + 0.5) / levels as f64) {
            centroids[level] = *u;
            level += 1;
        }
        if level >= levels {
            break;
        }
    }
    while level < levels {
        centroids[level] = us[GRID - 1];
        level += 1;
    }
    // Lloyd iterations: boundaries at midpoints, centroids at cell means.
    for _ in 0..50 {
        let mut sums = vec![0.0f64; levels];
        let mut wsums = vec![0.0f64; levels];
        for (u, w) in us.iter().zip(weights.iter()) {
            let mut best = 0usize;
            let mut best_dist = f64::INFINITY;
            for (idx, c) in centroids.iter().enumerate() {
                let d = (u - c).abs();
                if d < best_dist {
                    best_dist = d;
                    best = idx;
                }
            }
            sums[best] += u * w;
            wsums[best] += w;
        }
        for idx in 0..levels {
            if wsums[idx] > 0.0 {
                centroids[idx] = sums[idx] / wsums[idx];
            }
        }
    }
    centroids.sort_by(|a, b| a.partial_cmp(b).unwrap());
    centroids
}

fn nearest_centroid(codebook: &[f64], u: f64) -> usize {
    let mut lo = 0usize;
    let mut hi = codebook.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if codebook[mid] < u {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let mut best = lo.min(codebook.len() - 1);
    if best > 0 && (u - codebook[best - 1]).abs() <= (u - codebook[best]).abs() {
        best -= 1;
    }
    best
}

fn pack_codes(indices: &[usize], bits: u8) -> Vec<u8> {
    let total_bits = indices.len() * bits as usize;
    let mut out = vec![0u8; total_bits.div_ceil(8)];
    for (i, &code) in indices.iter().enumerate() {
        for b in 0..bits as usize {
            if code >> b & 1 == 1 {
                let bit = i * bits as usize + b;
                out[bit / 8] |= 1 << (bit % 8);
            }
        }
    }
    out
}

fn unpack_codes(packed: &[u8], count: usize, bits: u8) -> Vec<usize> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let mut code = 0usize;
        for b in 0..bits as usize {
            let bit = i * bits as usize + b;
            if packed
                .get(bit / 8)
                .is_some_and(|byte| byte >> (bit % 8) & 1 == 1)
            {
                code |= 1 << b;
            }
        }
        out.push(code);
    }
    out
}

#[derive(Debug)]
pub struct TurboQuantCode {
    pub norm: f32,
    pub residual_norm: f32,
    pub mse_packed: Vec<u8>,
    /// QJL sign bits (IP mode only; empty in MSE mode).
    pub qjl_bits: Vec<u8>,
}

pub struct TurboQuantCodec {
    config: TurboQuantConfig,
    dims: usize,
    padded_dims: usize,
    rotation: Rotation,
    residual_rotation: Option<Box<Rotation>>,
    codebook: Vec<f64>,
    stage_bits: u8,
}

#[allow(dead_code)]
impl TurboQuantCodec {
    pub fn new(dims: usize, config: TurboQuantConfig) -> TurboResult<Self> {
        if dims < 8 {
            return Err(TurboQuantError::InvalidDims);
        }
        if !(2..=4).contains(&config.bits) {
            return Err(TurboQuantError::InvalidBits);
        }
        let stage_bits = match config.mode {
            TurboQuantMode::Mse => config.bits,
            TurboQuantMode::InnerProduct => config.bits - 1,
        };
        let rotation = match config.rotation {
            RotationKind::Dense => dense_rotation(dims, config.seed),
            RotationKind::Hadamard => hadamard_rotation(dims, config.seed),
        };
        let padded_dims = rotation.padded_dims(dims);
        let residual_rotation = match config.mode {
            TurboQuantMode::Mse => None,
            TurboQuantMode::InnerProduct => Some(Box::new(match config.rotation {
                RotationKind::Dense => dense_rotation(dims, config.seed ^ 0x71),
                RotationKind::Hadamard => hadamard_rotation(dims, config.seed ^ 0x71),
            })),
        };
        let codebook = build_codebook(padded_dims, stage_bits);
        Ok(Self {
            config,
            dims,
            padded_dims,
            rotation,
            residual_rotation,
            codebook,
            stage_bits,
        })
    }

    fn stage1_rotated(&self, code: &TurboQuantCode) -> Vec<f64> {
        let indices = unpack_codes(&code.mse_packed, self.padded_dims, self.stage_bits);
        let scale = code.norm as f64 / (self.padded_dims as f64).sqrt();
        indices
            .iter()
            .map(|&idx| self.codebook[idx] * scale)
            .collect()
    }

    pub fn encode(&self, x: &[f32]) -> TurboResult<TurboQuantCode> {
        if x.len() != self.dims {
            return Err(TurboQuantError::DimensionMismatch);
        }
        if x.iter().any(|v| !v.is_finite()) {
            return Err(TurboQuantError::NonFiniteInput);
        }
        let norm: f64 = x
            .iter()
            .map(|v| (*v as f64) * (*v as f64))
            .sum::<f64>()
            .sqrt();
        let mut rotated = Vec::new();
        self.rotation.apply(x, &mut rotated);
        let scale = if norm > 0.0 {
            (self.padded_dims as f64).sqrt() / norm
        } else {
            0.0
        };
        let indices: Vec<usize> = rotated
            .iter()
            .map(|&v| nearest_centroid(&self.codebook, v as f64 * scale))
            .collect();
        let mse_packed = pack_codes(&indices, self.stage_bits);
        let (residual_norm, qjl_bits) = match &self.residual_rotation {
            None => (0.0f32, Vec::new()),
            Some(res_rotation) => {
                let mut code = TurboQuantCode {
                    norm: norm as f32,
                    residual_norm: 0.0,
                    mse_packed: mse_packed.clone(),
                    qjl_bits: Vec::new(),
                };
                let x_hat = self.decode_mse_vec(&code);
                let residual: Vec<f32> = x.iter().zip(&x_hat).map(|(a, b)| a - b).collect();
                let rnorm: f64 = residual
                    .iter()
                    .map(|v| (*v as f64) * (*v as f64))
                    .sum::<f64>()
                    .sqrt();
                let mut z = Vec::new();
                res_rotation.apply(&residual, &mut z);
                let sign_indices: Vec<usize> =
                    z.iter().map(|&v| if v >= 0.0 { 1 } else { 0 }).collect();
                code.residual_norm = rnorm as f32;
                (rnorm as f32, pack_codes(&sign_indices, 1))
            }
        };
        Ok(TurboQuantCode {
            norm: norm as f32,
            residual_norm,
            mse_packed,
            qjl_bits,
        })
    }

    fn decode_mse_vec(&self, code: &TurboQuantCode) -> Vec<f32> {
        let y_hat: Vec<f32> = self
            .stage1_rotated(code)
            .iter()
            .map(|v| *v as f32)
            .collect();
        let mut out = Vec::new();
        self.rotation.apply_inverse(&y_hat, &mut out, self.dims);
        out
    }

    pub fn decode_mse(&self, code: &TurboQuantCode, out: &mut [f32]) -> TurboResult<()> {
        if out.len() != self.dims {
            return Err(TurboQuantError::DimensionMismatch);
        }
        let decoded = self.decode_mse_vec(code);
        out.copy_from_slice(&decoded);
        Ok(())
    }

    /// Unbiased (IP mode) or stage-1 (MSE mode) inner-product estimate.
    pub fn estimate_dot(&self, code: &TurboQuantCode, query: &[f32]) -> TurboResult<f64> {
        if query.len() != self.dims {
            return Err(TurboQuantError::DimensionMismatch);
        }
        if query.iter().any(|v| !v.is_finite()) {
            return Err(TurboQuantError::NonFiniteInput);
        }
        let mut q_rot = Vec::new();
        self.rotation.apply(query, &mut q_rot);
        let y_hat = self.stage1_rotated(code);
        let mut estimate: f64 = y_hat.iter().zip(&q_rot).map(|(a, b)| a * (*b as f64)).sum();
        if let Some(res_rotation) = &self.residual_rotation {
            let mut q2 = Vec::new();
            res_rotation.apply(query, &mut q2);
            let mut sign_sum = 0.0f64;
            for (i, &v) in q2.iter().enumerate() {
                let bit = code
                    .qjl_bits
                    .get(i / 8)
                    .is_some_and(|byte| byte >> (i % 8) & 1 == 1);
                sign_sum += if bit { v as f64 } else { -(v as f64) };
            }
            let d2 = res_rotation.padded_dims(self.dims) as f64;
            estimate += (std::f64::consts::PI / 2.0).sqrt() * code.residual_norm as f64 * sign_sum
                / d2.sqrt();
        }
        Ok(estimate)
    }

    /// Packed code bytes excluding the two f32 norms (8 B/vector,
    /// charged separately in any bit-budget comparison). Padding to
    /// the Hadamard size is included in the count.
    pub fn packed_len(&self) -> usize {
        (self.padded_dims * self.stage_bits as usize).div_ceil(8)
            + if self.config.mode == TurboQuantMode::InnerProduct {
                self.padded_dims.div_ceil(8)
            } else {
                0
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random_unit(n: usize, seed: u64) -> Vec<f32> {
        let mut rng = Rng::new(seed);
        let v: Vec<f32> = (0..n).map(|_| rng.next_gaussian() as f32).collect();
        let norm = v
            .iter()
            .map(|x| (*x as f64) * (*x as f64))
            .sum::<f64>()
            .sqrt();
        v.iter().map(|x| (*x as f64 / norm) as f32).collect()
    }

    fn config(bits: u8, mode: TurboQuantMode, rotation: RotationKind) -> TurboQuantConfig {
        TurboQuantConfig {
            bits,
            mode,
            seed: 7,
            rotation,
        }
    }

    #[test]
    fn rotation_roundtrip_and_norm_preservation() {
        for dims in [8usize, 100, 384, 512] {
            let x = pseudo_random_unit(dims, dims as u64);
            for rotation in [RotationKind::Dense, RotationKind::Hadamard] {
                if rotation == RotationKind::Dense && dims > 512 {
                    continue;
                }
                let codec =
                    TurboQuantCodec::new(dims, config(4, TurboQuantMode::Mse, rotation)).unwrap();
                let mut y = Vec::new();
                codec.rotation.apply(&x, &mut y);
                let ynorm: f64 = y
                    .iter()
                    .map(|v| (*v as f64) * (*v as f64))
                    .sum::<f64>()
                    .sqrt();
                assert!(
                    (ynorm - 1.0).abs() < 1e-4,
                    "{rotation:?} dims={dims} norm={ynorm}"
                );
                let mut back = Vec::new();
                codec.rotation.apply_inverse(&y, &mut back, dims);
                for (a, b) in x.iter().zip(&back) {
                    assert!((a - b).abs() < 1e-4, "{rotation:?} dims={dims} {a} vs {b}");
                }
            }
        }
    }

    #[test]
    fn packed_lengths_and_determinism() {
        let x = pseudo_random_unit(384, 5);
        for (bits, mode, expected_stage_bytes) in [
            (2u8, TurboQuantMode::Mse, 512 * 2 / 8),
            (3, TurboQuantMode::Mse, 512 * 3 / 8),
            (4, TurboQuantMode::InnerProduct, 512 * 3 / 8 + 512 / 8),
        ] {
            let codec =
                TurboQuantCodec::new(384, config(bits, mode, RotationKind::Hadamard)).unwrap();
            let a = codec.encode(&x).unwrap();
            let b = codec.encode(&x).unwrap();
            assert_eq!(a.mse_packed, b.mse_packed);
            assert_eq!(a.qjl_bits, b.qjl_bits);
            assert_eq!(a.mse_packed.len() + a.qjl_bits.len(), expected_stage_bytes);
            assert_eq!(codec.packed_len(), expected_stage_bytes);
        }
        // Non-divisible sizes pin div_ceil (100 dims x 3 bits = 38 bytes,
        // not the truncated 37).
        let x100 = pseudo_random_unit(100, 5);
        let codec =
            TurboQuantCodec::new(100, config(3, TurboQuantMode::Mse, RotationKind::Dense)).unwrap();
        let code = codec.encode(&x100).unwrap();
        assert_eq!(code.mse_packed.len(), 38);
        assert_eq!(codec.packed_len(), 38);
    }

    #[test]
    fn mse_ordering_by_bits() {
        let dims = 384;
        let mut rel = std::collections::HashMap::new();
        for bits in [2u8, 3, 4] {
            let codec = TurboQuantCodec::new(
                dims,
                config(bits, TurboQuantMode::Mse, RotationKind::Hadamard),
            )
            .unwrap();
            let mut sum = 0.0f64;
            for s in 0..32u64 {
                let x = pseudo_random_unit(dims, 100 + s);
                let code = codec.encode(&x).unwrap();
                let mut out = vec![0.0f32; dims];
                codec.decode_mse(&code, &mut out).unwrap();
                let err: f64 = x
                    .iter()
                    .zip(&out)
                    .map(|(a, b)| {
                        let d = (*a as f64) - (*b as f64);
                        d * d
                    })
                    .sum();
                sum += err;
            }
            rel.insert(bits, sum / 32.0);
        }
        assert!(rel[&4] < rel[&3], "4bit {} !< 3bit {}", rel[&4], rel[&3]);
        assert!(rel[&3] < rel[&2], "3bit {} !< 2bit {}", rel[&3], rel[&2]);
    }

    #[test]
    fn inner_product_estimator_bias() {
        let dims = 384;
        let codec_ip = TurboQuantCodec::new(
            dims,
            config(3, TurboQuantMode::InnerProduct, RotationKind::Hadamard),
        )
        .unwrap();
        let codec_mse =
            TurboQuantCodec::new(dims, config(3, TurboQuantMode::Mse, RotationKind::Hadamard))
                .unwrap();
        // Stage-1-only at equal stage-1 bits (IP mode spends 2 of its
        // 3 total bits here; the QJL bit must beat this, not the 3-bit
        // pure-MSE codec):
        // MSE mode with 2 bits. The QJL correction must beat it.
        let codec_stage1 =
            TurboQuantCodec::new(dims, config(2, TurboQuantMode::Mse, RotationKind::Hadamard))
                .unwrap();
        let mut ip_errors = Vec::new();
        let mut mse_errors = Vec::new();
        let mut stage1_errors = Vec::new();
        let mut truths = Vec::new();
        let mut estimates = Vec::new();
        for s in 0..200u64 {
            let x = pseudo_random_unit(dims, 500 + s);
            let q = pseudo_random_unit(dims, 900 + s);
            let truth: f64 = x
                .iter()
                .zip(&q)
                .map(|(a, b)| (*a as f64) * (*b as f64))
                .sum();
            truths.push(truth);
            let code_ip = codec_ip.encode(&x).unwrap();
            let est_ip = codec_ip.estimate_dot(&code_ip, &q).unwrap();
            estimates.push(est_ip);
            ip_errors.push(est_ip - truth);
            let code_mse = codec_mse.encode(&x).unwrap();
            let est_mse = codec_mse.estimate_dot(&code_mse, &q).unwrap();
            mse_errors.push(est_mse - truth);
            let code_s1 = codec_stage1.encode(&x).unwrap();
            let est_s1 = codec_stage1.estimate_dot(&code_s1, &q).unwrap();
            stage1_errors.push(est_s1 - truth);
        }
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
        let rmse = |v: &[f64]| (v.iter().map(|e| e * e).sum::<f64>() / v.len() as f64).sqrt();
        // Conditional calibration: regression slope of estimate on truth.
        // A mis-scaled QJL term (e.g. dividing by D instead of sqrt(D))
        // leaves slope near the stage-1 shrinkage (~0.88) while the
        // unconditional mean error stays ~0 on symmetric pairs, so the
        // slope — not the mean — is the load-bearing assertion.
        let mt = mean(&truths);
        let me = mean(&estimates);
        let slope = truths
            .iter()
            .zip(&estimates)
            .map(|(t, e)| (t - mt) * (e - me))
            .sum::<f64>()
            / truths.iter().map(|t| (t - mt).powi(2)).sum::<f64>();
        // Aligned pairs (q == x, truth == 1): a shrinking estimator
        // shows up directly as mean < 1.
        let mut aligned_sum = 0.0f64;
        for s in 0..50u64 {
            let x = pseudo_random_unit(dims, 2000 + s);
            let code = codec_ip.encode(&x).unwrap();
            aligned_sum += codec_ip.estimate_dot(&code, &x).unwrap();
        }
        let aligned_mean = aligned_sum / 50.0;
        eprintln!(
            "IP bias={:.5} rmse={:.5} slope={:.4} aligned={:.4} | MSE3 rmse={:.5} | S1-2bit rmse={:.5}",
            mean(&ip_errors),
            rmse(&ip_errors),
            slope,
            aligned_mean,
            rmse(&mse_errors),
            rmse(&stage1_errors)
        );
        let ip_bias = mean(&ip_errors).abs();
        let se = rmse(&ip_errors) / (ip_errors.len() as f64).sqrt();
        assert!(ip_bias < 3.0 * se + 0.005, "IP bias {ip_bias} vs 3SE {se}");
        assert!(rmse(&ip_errors) < 0.08, "IP rmse {}", rmse(&ip_errors));
        assert!(
            (0.95..=1.05).contains(&slope),
            "IP estimator slope {slope} outside [0.95, 1.05]"
        );
        assert!(
            aligned_mean > 0.95,
            "aligned-pair mean estimate {aligned_mean} must be near 1"
        );
        assert!(
            rmse(&ip_errors) < rmse(&stage1_errors),
            "QJL correction must beat stage-1-only at equal stage-1 bits"
        );
    }

    #[test]
    fn rejects_invalid_inputs() {
        assert!(matches!(
            TurboQuantCodec::new(4, TurboQuantConfig::default()),
            Err(TurboQuantError::InvalidDims)
        ));
        let bad = TurboQuantConfig {
            bits: 5,
            ..TurboQuantConfig::default()
        };
        assert!(matches!(
            TurboQuantCodec::new(64, bad),
            Err(TurboQuantError::InvalidBits)
        ));
        let codec = TurboQuantCodec::new(64, TurboQuantConfig::default()).unwrap();
        assert!(matches!(
            codec.encode(&[1.0; 63]),
            Err(TurboQuantError::DimensionMismatch)
        ));
        let mut v = vec![0.0f32; 64];
        v[0] = f32::NAN;
        assert!(matches!(
            codec.encode(&v),
            Err(TurboQuantError::NonFiniteInput)
        ));
        let zero = vec![0.0f32; 64];
        let code = codec.encode(&zero).unwrap();
        let mut out = vec![9.0f32; 64];
        codec.decode_mse(&code, &mut out).unwrap();
        assert!(out.iter().all(|x| *x == 0.0));
    }

    /// Corpus recall evaluation (T07 gate): TurboQuant-estimated
    /// top-10 vs exact dot-product top-10 on a real embedding dump.
    /// Ignored by default; run with:
    ///   TURBOQUANT_CORPUS_DIR=/path/to/dump \
    ///     cargo test -p turso_core --lib turboquant_corpus_eval -- --ignored --nocapture
    /// Dump format (same as T08): corpus.bin/query.bin raw f32 LE,
    /// corpus_ids.tsv, query_ids.tsv, qrels.tsv, meta.json with dims.
    #[test]
    #[ignore = "needs external corpus dump via TURBOQUANT_CORPUS_DIR"]
    fn turboquant_corpus_eval() {
        let dir =
            std::env::var_os("TURBOQUANT_CORPUS_DIR").expect("TURBOQUANT_CORPUS_DIR must be set");
        let read_f32 = |name: &str| -> Vec<f32> {
            let bytes = std::fs::read(std::path::Path::new(&dir).join(name)).unwrap();
            bytes
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect()
        };
        let meta = std::fs::read_to_string(std::path::Path::new(&dir).join("meta.json")).unwrap();
        let dims = {
            let pos = meta.find("\"dims\":").unwrap();
            meta[pos + 7..]
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<usize>()
                .unwrap()
        };
        let corpus = read_f32("corpus.bin");
        let queries = read_f32("query.bin");
        let rows = corpus.len() / dims;
        let query_rows = queries.len() / dims;
        let corpus_ids: Vec<String> =
            std::fs::read_to_string(std::path::Path::new(&dir).join("corpus_ids.tsv"))
                .unwrap()
                .lines()
                .map(|s| s.to_owned())
                .collect();
        let query_ids: Vec<String> =
            std::fs::read_to_string(std::path::Path::new(&dir).join("query_ids.tsv"))
                .unwrap()
                .lines()
                .map(|s| s.to_owned())
                .collect();
        assert_eq!(corpus_ids.len(), rows);
        assert_eq!(query_ids.len(), query_rows);
        let id_to_idx: std::collections::HashMap<&str, usize> = corpus_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.as_str(), i))
            .collect();
        // qrels: doc_index -> graded gain, per query index.
        let mut qrels: std::collections::HashMap<usize, Vec<(usize, f64)>> =
            std::collections::HashMap::new();
        let qid_to_idx: std::collections::HashMap<&str, usize> = query_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.as_str(), i))
            .collect();
        for line in std::fs::read_to_string(std::path::Path::new(&dir).join("qrels.tsv"))
            .unwrap()
            .lines()
        {
            let mut parts = line.split('\t');
            let (Some(q), Some(d), Some(s)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            if let (Some(&qi), Some(&di)) = (qid_to_idx.get(q), id_to_idx.get(d)) {
                if let Ok(gain) = s.parse::<f64>() {
                    qrels.entry(qi).or_default().push((di, gain));
                }
            }
        }
        let eval_queries: Vec<usize> = (0..query_rows)
            .filter(|qi| qrels.get(qi).is_some_and(|v| !v.is_empty()))
            .collect();
        assert!(!eval_queries.is_empty(), "no qrel'd queries in dump");

        let exact_top10 = |q: &[f32]| -> Vec<usize> {
            let mut scored: Vec<(f64, usize)> = (0..rows)
                .map(|i| {
                    let d = &corpus[i * dims..(i + 1) * dims];
                    (
                        q.iter()
                            .zip(d.iter())
                            .map(|(a, b)| (*a as f64) * (*b as f64))
                            .sum(),
                        i,
                    )
                })
                .collect();
            scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            scored.truncate(10);
            scored.into_iter().map(|(_, i)| i).collect()
        };
        let recall = |est: &[usize], exact: &[usize]| -> f64 {
            est.iter().filter(|i| exact.contains(i)).count() as f64 / exact.len() as f64
        };

        for (bits, mode, label) in [
            (3u8, TurboQuantMode::InnerProduct, "ip3"),
            (2u8, TurboQuantMode::InnerProduct, "ip2"),
            (4u8, TurboQuantMode::InnerProduct, "ip4"),
            (3u8, TurboQuantMode::Mse, "mse3-decode"),
        ] {
            let codec =
                TurboQuantCodec::new(dims, config(bits, mode, RotationKind::Hadamard)).unwrap();
            let codes: Vec<_> = (0..rows)
                .map(|i| codec.encode(&corpus[i * dims..(i + 1) * dims]).unwrap())
                .collect();
            let mut total_recall = 0.0;
            for &qi in &eval_queries {
                let q = &queries[qi * dims..(qi + 1) * dims];
                let mut scored: Vec<(f64, usize)> = Vec::with_capacity(rows);
                let mut decoded = vec![0.0f32; dims];
                for (i, code) in codes.iter().enumerate() {
                    let est = match mode {
                        TurboQuantMode::InnerProduct => codec.estimate_dot(code, q).unwrap(),
                        TurboQuantMode::Mse => {
                            codec.decode_mse(code, &mut decoded).unwrap();
                            q.iter()
                                .zip(decoded.iter())
                                .map(|(a, b)| (*a as f64) * (*b as f64))
                                .sum()
                        }
                    };
                    scored.push((est, i));
                }
                scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                scored.truncate(10);
                let est_top10: Vec<usize> = scored.into_iter().map(|(_, i)| i).collect();
                total_recall += recall(&est_top10, &exact_top10(q));
            }
            let mean_recall = total_recall / eval_queries.len() as f64;
            eprintln!(
                "turboquant {label}: mean recall@10 = {mean_recall:.4} over {} queries",
                eval_queries.len()
            );
            assert!(
                mean_recall > 0.3,
                "{label} recall@10 {mean_recall} below sanity floor"
            );

            // Two-stage measurement (priority experiment): TQ as
            // candidate generator (top-100), exact rerank of those
            // candidates. Recall ceiling = candidate recall@100.
            if label == "ip3" {
                let mut cand_recall = 0.0;
                let mut reranked_recall = 0.0;
                for &qi in &eval_queries {
                    let q = &queries[qi * dims..(qi + 1) * dims];
                    let mut scored: Vec<(f64, usize)> = Vec::with_capacity(rows);
                    for (i, code) in codes.iter().enumerate() {
                        scored.push((codec.estimate_dot(code, q).unwrap(), i));
                    }
                    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    scored.truncate(100);
                    let candidates: Vec<usize> = scored.iter().map(|(_, i)| *i).collect();
                    let exact = exact_top10(q);
                    cand_recall += recall(&candidates, &exact);
                    // Exact rerank of the 100 candidates.
                    let mut exact_scored: Vec<(f64, usize)> = candidates
                        .iter()
                        .map(|&i| {
                            let d = &corpus[i * dims..(i + 1) * dims];
                            (
                                q.iter()
                                    .zip(d.iter())
                                    .map(|(a, b)| (*a as f64) * (*b as f64))
                                    .sum(),
                                i,
                            )
                        })
                        .collect();
                    exact_scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    exact_scored.truncate(10);
                    let reranked: Vec<usize> = exact_scored.into_iter().map(|(_, i)| i).collect();
                    reranked_recall += recall(&reranked, &exact);
                }
                eprintln!(
                    "turboquant ip3 two-stage: candidate recall@100 (vs exact top10) = {:.4}, after exact rerank recall@10 = {:.4} over {} queries",
                    cand_recall / eval_queries.len() as f64,
                    reranked_recall / eval_queries.len() as f64,
                    eval_queries.len()
                );
                // Compressed rerank: same ip3 codes decoded (stage-1
                // MSE reconstruction), no fp32 side storage.
                let mut mse_recall = 0.0;
                let mut decoded = vec![0.0f32; dims];
                for &qi in &eval_queries {
                    let q = &queries[qi * dims..(qi + 1) * dims];
                    let mut scored: Vec<(f64, usize)> = Vec::with_capacity(rows);
                    for (i, code) in codes.iter().enumerate() {
                        scored.push((codec.estimate_dot(code, q).unwrap(), i));
                    }
                    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    scored.truncate(100);
                    let mut rescored: Vec<(f64, usize)> = Vec::with_capacity(100);
                    for &i in scored.iter().map(|(_, i)| i) {
                        codec.decode_mse(&codes[i], &mut decoded).unwrap();
                        let d: f64 = q
                            .iter()
                            .zip(decoded.iter())
                            .map(|(a, b)| (*a as f64) * (*b as f64))
                            .sum();
                        rescored.push((d, i));
                    }
                    rescored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    rescored.truncate(10);
                    let top10: Vec<usize> = rescored.into_iter().map(|(_, i)| i).collect();
                    mse_recall += recall(&top10, &exact_top10(q));
                }

                // Float8 rerank: candidates are re-scored from a
                // min/max 8-bit side representation (1 byte/coordinate
                // + alpha/shift), no fp32 storage. Query stays fp32;
                // the f8 dot kernel handles mixed f32 query via the
                // Vector API by constructing an f32 query vector.
                let mut f8_recall = 0.0;
                let f8_codes: Vec<Vec<u8>> = (0..rows)
                    .map(|i| {
                        let d = &corpus[i * dims..(i + 1) * dims];
                        let (mn, mx) = d
                            .iter()
                            .fold((f32::INFINITY, f32::NEG_INFINITY), |(mn, mx), &x| {
                                (mn.min(x), mx.max(x))
                            });
                        let alpha = (mx - mn) / 255.0;
                        d.iter()
                            .map(|&x| {
                                if alpha == 0.0 {
                                    0u8
                                } else {
                                    (((x - mn) / alpha + 0.5) as i32).clamp(0, 255) as u8
                                }
                            })
                            .collect()
                    })
                    .collect();
                let f8_params: Vec<(f32, f32)> = (0..rows)
                    .map(|i| {
                        let d = &corpus[i * dims..(i + 1) * dims];
                        let (mn, mx) = d
                            .iter()
                            .fold((f32::INFINITY, f32::NEG_INFINITY), |(mn, mx), &x| {
                                (mn.min(x), mx.max(x))
                            });
                        ((mx - mn) / 255.0, mn)
                    })
                    .collect();
                for &qi in &eval_queries {
                    let q = &queries[qi * dims..(qi + 1) * dims];
                    let mut scored: Vec<(f64, usize)> = Vec::with_capacity(rows);
                    for (i, code) in codes.iter().enumerate() {
                        scored.push((codec.estimate_dot(code, q).unwrap(), i));
                    }
                    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    scored.truncate(100);
                    let mut rescored: Vec<(f64, usize)> = Vec::with_capacity(100);
                    for &i in scored.iter().map(|(_, i)| i) {
                        let (alpha, shift) = f8_params[i];
                        let qb: Vec<u8> = f8_codes[i].clone();
                        let doc_vec = crate::vector::vector_types::Vector::from_f8(
                            dims,
                            crate::types::ValueBlob::from(qb),
                            alpha,
                            shift,
                        )
                        .unwrap();
                        let query_vec = crate::vector::vector_types::Vector {
                            vector_type: crate::vector::vector_types::VectorType::Float32Dense,
                            dims,
                            owned: Some(crate::types::ValueBlob::from(
                                q.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>(),
                            )),
                            refer: None,
                        };
                        // Mixed f8 x f32 dot via the kernel (returns
                        // negated dot per distance convention).
                        let d = -crate::vector::operations::distance_dot::vector_distance_dot(
                            &doc_vec, &query_vec,
                        )
                        .unwrap();
                        rescored.push((d, i));
                    }
                    rescored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    rescored.truncate(10);
                    let top10: Vec<usize> = rescored.into_iter().map(|(_, i)| i).collect();
                    f8_recall += recall(&top10, &exact_top10(q));
                }
                eprintln!(
                    "turboquant ip3 two-stage f8 rerank recall@10 = {:.4} over {} queries (side bytes/doc = {})",
                    f8_recall / eval_queries.len() as f64,
                    eval_queries.len(),
                    dims + 8
                );
                // Control arms (owner review): Float8 standalone scan
                // (no TQ stage) and Q4 standalone / TQ+Q4 rerank.
                // Q4 = per-vector min/max 4-bit (2 coords/byte).
                let q4_quantize = |d: &[f32]| -> (Vec<u8>, f32, f32) {
                    let (mn, mx) = d
                        .iter()
                        .fold((f32::INFINITY, f32::NEG_INFINITY), |(mn, mx), &x| {
                            (mn.min(x), mx.max(x))
                        });
                    let a = (mx - mn) / 15.0;
                    let mut out = vec![0u8; dims.div_ceil(2)];
                    for (i, &x) in d.iter().enumerate() {
                        let q = if a == 0.0 {
                            0u8
                        } else {
                            (((x - mn) / a + 0.5) as i32).clamp(0, 15) as u8
                        };
                        if i % 2 == 0 {
                            out[i / 2] |= q << 4;
                        } else {
                            out[i / 2] |= q;
                        }
                    }
                    (out, a, mn)
                };
                let q4_dot = |qa: &(Vec<u8>, f32, f32), q: &[f32]| -> f64 {
                    let mut acc = 0.0f64;
                    for (i, &qv) in q.iter().enumerate() {
                        let byte = qa.0[i / 2];
                        let code = if i % 2 == 0 { byte >> 4 } else { byte & 0xF };
                        acc += ((qa.1 * code as f32 + qa.2) as f64) * (qv as f64);
                    }
                    acc
                };
                let mut f8_standalone = 0.0f64;
                let mut q4_standalone = 0.0f64;
                let mut tq_q4 = 0.0f64;
                let q4_codes: Vec<(Vec<u8>, f32, f32)> = (0..rows)
                    .map(|i| q4_quantize(&corpus[i * dims..(i + 1) * dims]))
                    .collect();
                for &qi in &eval_queries {
                    let q = &queries[qi * dims..(qi + 1) * dims];
                    let exact = exact_top10(q);
                    // F8 standalone: full scan with f8 dot kernel.
                    let mut scored: Vec<(f64, usize)> = Vec::with_capacity(rows);
                    let query_vec = crate::vector::vector_types::Vector {
                        vector_type: crate::vector::vector_types::VectorType::Float32Dense,
                        dims,
                        owned: Some(crate::types::ValueBlob::from(
                            q.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>(),
                        )),
                        refer: None,
                    };
                    for i in 0..rows {
                        let (alpha, shift) = f8_params[i];
                        let doc_vec = crate::vector::vector_types::Vector::from_f8(
                            dims,
                            crate::types::ValueBlob::from(f8_codes[i].clone()),
                            alpha,
                            shift,
                        )
                        .unwrap();
                        let d = -crate::vector::operations::distance_dot::vector_distance_dot(
                            &doc_vec, &query_vec,
                        )
                        .unwrap();
                        scored.push((d, i));
                    }
                    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    scored.truncate(10);
                    f8_standalone +=
                        recall(&scored.iter().map(|(_, i)| *i).collect::<Vec<_>>(), &exact);
                    // Q4 standalone.
                    let mut scored: Vec<(f64, usize)> =
                        (0..rows).map(|i| (q4_dot(&q4_codes[i], q), i)).collect();
                    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    scored.truncate(10);
                    q4_standalone +=
                        recall(&scored.iter().map(|(_, i)| *i).collect::<Vec<_>>(), &exact);
                    // TQ ip3 candidates + Q4 rerank.
                    let mut cand: Vec<(f64, usize)> = Vec::with_capacity(rows);
                    for (i, code) in codes.iter().enumerate() {
                        cand.push((codec.estimate_dot(code, q).unwrap(), i));
                    }
                    cand.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    cand.truncate(100);
                    let mut rescored: Vec<(f64, usize)> = cand
                        .iter()
                        .map(|(_, i)| (q4_dot(&q4_codes[*i], q), *i))
                        .collect();
                    rescored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                    rescored.truncate(10);
                    tq_q4 += recall(
                        &rescored.iter().map(|(_, i)| *i).collect::<Vec<_>>(),
                        &exact,
                    );
                }
                let nq = eval_queries.len() as f64;
                eprintln!(
                    "controls: f8-standalone recall@10 = {:.4} ({} B/doc), q4-standalone = {:.4} ({} B/doc), tq-ip3+q4-rerank = {:.4} ({} B/doc total)",
                    f8_standalone / nq,
                    dims + 8,
                    q4_standalone / nq,
                    dims.div_ceil(2) + 8,
                    tq_q4 / nq,
                    codec.packed_len() + 8 + dims.div_ceil(2) + 8
                );

                // Matryoshka-style cascade rerank (owner request):
                // candidates reranked by *prefix* dot products stored
                // quantized — first at 256 dims (Q4 side repr), then
                // survivors re-scored at 128 dims... i.e. coarse-to-fine
                // truncated representations instead of full-width side
                // data. Storage counted as the union layout: prefix-256
                // Q4 bytes (128 B) serve as the first stage; the
                // 128-dim stage reuses the same bytes' first half.
                let mut matryoshka_recall = 0.0f64;
                let cascade_bytes = 256 / 2 + 8; // Q4@256 side bytes/doc
                {
                    // Precompute Q4 codes truncated to 256 dims.
                    let q4_256: Vec<(Vec<u8>, f32, f32)> = (0..rows)
                        .map(|i| q4_quantize(&corpus[i * dims..i * dims + 256]))
                        .collect();
                    for &qi in &eval_queries {
                        let q = &queries[qi * dims..(qi + 1) * dims];
                        let exact = exact_top10(q);
                        // Stage candidates from TQ ip3 (existing codes).
                        let mut cand: Vec<(f64, usize)> = Vec::with_capacity(rows);
                        for (i, code) in codes.iter().enumerate() {
                            cand.push((codec.estimate_dot(code, q).unwrap(), i));
                        }
                        cand.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                        cand.truncate(100);
                        // Stage 1: Q4@256 prefix dot -> top 20.
                        let mut s1: Vec<(f64, usize)> = cand
                            .iter()
                            .map(|(_, i)| (q4_dot(&q4_256[*i], &q[..256]), *i))
                            .collect();
                        s1.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                        s1.truncate(20);
                        // Stage 2: Q4@128 prefix dot (first half of the
                        // same packed bytes) -> top 10.
                        let q4_128: Vec<(Vec<u8>, f32, f32)> = s1
                            .iter()
                            .map(|(_, i)| {
                                let full = &q4_256[*i];
                                (full.0[..64].to_vec(), full.1, full.2)
                            })
                            .collect();
                        let mut s2: Vec<(f64, usize)> = s1
                            .iter()
                            .enumerate()
                            .map(|(j, (_, i))| (q4_dot(&q4_128[j], &q[..128]), *i))
                            .collect();
                        s2.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                        s2.truncate(10);
                        matryoshka_recall +=
                            recall(&s2.iter().map(|(_, i)| *i).collect::<Vec<_>>(), &exact);
                    }
                }
                eprintln!(
                    "matryoshka control: tq-ip3 + Q4@256->Q4@128 cascade rerank recall@10 = {:.4} ({} B/doc cascade side; {} B/doc incl. TQ codes+norms)",
                    matryoshka_recall / nq,
                    cascade_bytes,
                    codec.packed_len() + 8 + cascade_bytes
                );
                eprintln!(
                    "turboquant ip3 two-stage mse-decode rerank recall@10 = {:.4} over {} queries",
                    mse_recall / eval_queries.len() as f64,
                    eval_queries.len()
                );
            }
        }
    }

    /// f32 -> f16 bits (round-to-nearest-even for the normal range;
    /// subnormals flushed through the generic path via f32 arithmetic
    /// fallback is unnecessary for embedding-scale values) and back.
    /// Used by the PBQ eval so the Fp16 preset measures *stored* f16
    /// precision, not in-memory f32.
    fn f32_to_f16_bits(x: f32) -> u16 {
        let bits = x.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xff) as i32;
        let mant = bits & 0x7fffff;
        if exp == 0xff {
            // Inf/NaN
            return sign | 0x7c00 | if mant != 0 { 0x200 } else { 0 };
        }
        let e = exp - 127 + 15;
        if e >= 31 {
            return sign | 0x7c00;
        }
        if e <= 0 {
            if e < -10 {
                return sign;
            }
            // Subnormal f16: shift mantissa with rounding.
            let m = mant | 0x800000;
            let shift = 14 - e;
            let half_m = (m >> shift) + ((1u32 << (shift - 1)) & m >> (shift - 1) & 1);
            let _ = half_m;
            let rounded = (m + (1u32 << (shift - 1))) >> shift;
            return sign | rounded as u16;
        }
        // Normal: round mantissa 23->10 bits (nearest-even).
        let mut m10 = mant >> 13;
        let rem = mant & 0x1fff;
        if rem > 0x1000 || (rem == 0x1000 && (m10 & 1) == 1) {
            m10 += 1;
            if m10 == 0x400 {
                return sign | (((e + 1) as u16) << 10);
            }
        }
        sign | (((e as u16) & 0x1f) << 10) | (m10 as u16)
    }

    fn f16_bits_to_f32(h: u16) -> f32 {
        let sign = ((h as u32) & 0x8000) << 16;
        let exp = ((h >> 10) & 0x1f) as u32;
        let mant = (h & 0x3ff) as u32;
        if exp == 0 {
            if mant == 0 {
                return f32::from_bits(sign);
            }
            // Subnormal: normalize.
            let mut e = 127 - 14;
            let mut m = mant;
            while m & 0x400 == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x3ff;
            return f32::from_bits(sign | (e << 23) | (m << 13));
        }
        if exp == 31 {
            return f32::from_bits(sign | 0x7f80_0000 | (mant << 13));
        }
        f32::from_bits(sign | ((exp + 112) << 23) | (mant << 13))
    }

    fn round_to_fp16(x: f32) -> f32 {
        f16_bits_to_f32(f32_to_f16_bits(x))
    }

    /// Progressive Blockwise TurboQuant (owner experiment): blocks of
    /// the Matryoshka prefix ladder ([0,128), [128,256), [256,512),
    /// [512,768) when present) stored with *different* precision per
    /// block — FP16 head, FP8, TQ4, TQ2 tail — each TQ block with its
    /// own independent rotation (never mixing coordinates across
    /// prefix boundaries). Search is a funnel: score block 1 for all
    /// rows, keep shortlist, add block 2, etc., reusing partial dots
    /// and prefix norms (cosine via prefix-normalized partials).
    ///
    /// Dump here is 512-d, so the ladder is 128/128/256 (768 block
    /// absent — reported, not faked). Run:
    ///   PBQ_CORPUS_DIR=/path/to/gemma512-dump \
    ///     cargo test -p turso_core --lib progressive_blockwise -- --ignored --nocapture
    #[test]
    #[ignore = "needs external corpus dump via PBQ_CORPUS_DIR"]
    fn progressive_blockwise_eval() {
        let dir = std::env::var_os("PBQ_CORPUS_DIR").expect("PBQ_CORPUS_DIR must be set");
        let read_f32 = |name: &str| -> Vec<f32> {
            let bytes = std::fs::read(std::path::Path::new(&dir).join(name)).unwrap();
            bytes
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect()
        };
        let meta = std::fs::read_to_string(std::path::Path::new(&dir).join("meta.json")).unwrap();
        let dims = {
            let pos = meta.find("\"dims\":").unwrap();
            meta[pos + 7..]
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<usize>()
                .unwrap()
        };
        let corpus = read_f32("corpus.bin");
        let queries = read_f32("query.bin");
        let rows = corpus.len() / dims;
        let query_rows = queries.len() / dims;
        let corpus_ids: Vec<String> =
            std::fs::read_to_string(std::path::Path::new(&dir).join("corpus_ids.tsv"))
                .unwrap()
                .lines()
                .map(|s| s.to_owned())
                .collect();
        let query_ids: Vec<String> =
            std::fs::read_to_string(std::path::Path::new(&dir).join("query_ids.tsv"))
                .unwrap()
                .lines()
                .map(|s| s.to_owned())
                .collect();
        assert_eq!(corpus_ids.len(), rows);
        assert_eq!(query_ids.len(), query_rows);
        let id_to_idx: std::collections::HashMap<&str, usize> = corpus_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.as_str(), i))
            .collect();
        let qid_to_idx: std::collections::HashMap<&str, usize> = query_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.as_str(), i))
            .collect();
        let mut qrels: std::collections::HashMap<usize, Vec<(usize, f64)>> =
            std::collections::HashMap::new();
        for line in std::fs::read_to_string(std::path::Path::new(&dir).join("qrels.tsv"))
            .unwrap()
            .lines()
        {
            let mut parts = line.split('\t');
            let (Some(q), Some(d), Some(s)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            if let (Some(&qi), Some(&di)) = (qid_to_idx.get(q), id_to_idx.get(d)) {
                if let Ok(gain) = s.parse::<f64>() {
                    qrels.entry(qi).or_default().push((di, gain));
                }
            }
        }
        let eval_queries: Vec<usize> = (0..query_rows)
            .filter(|qi| qrels.get(qi).is_some_and(|v| !v.is_empty()))
            .collect();
        assert!(!eval_queries.is_empty(), "no qrel'd queries in dump");

        // Block ladder from dims: [128, 128, rest... capped at 256 blocks]
        let mut blocks: Vec<(usize, usize)> = Vec::new(); // (start, len)
        let mut at = 0usize;
        for blen in [128usize, 128, 256, 256] {
            if at >= dims {
                break;
            }
            let len = blen.min(dims - at);
            blocks.push((at, len));
            at += len;
        }
        eprintln!("PBQ ladder blocks (start,len): {blocks:?} dims={dims}");

        let block_of = |i: usize| &corpus[i * dims..(i + 1) * dims];

        // Per-block encoders with independent rotations (seed offset
        // per block => independent Hadamard sign flips/rotations).
        #[derive(Clone, Copy, PartialEq)]
        enum Repr {
            Fp16,
            Fp8,
            Tq(u8),
        }
        let reprs_for = |preset: &[Repr]| -> Vec<Repr> {
            // preset indexed by block position; last repeats.
            (0..blocks.len())
                .map(|b| *preset.get(b).unwrap_or_else(|| preset.last().unwrap()))
                .collect()
        };

        // Encoded per-row per-block payloads.
        enum Encoded {
            Fp16(Vec<f32>),
            Fp8 { q: Vec<u8>, alpha: f32, shift: f32 },
            Tq(crate::vector::turboquant::TurboQuantCode),
        }
        struct BlockCodec {
            repr: Repr,
            tq: Option<TurboQuantCodec>,
        }
        let build_codecs = |reprs: &[Repr]| -> Vec<BlockCodec> {
            blocks
                .iter()
                .enumerate()
                .map(|(b, (_, len))| match reprs[b] {
                    Repr::Tq(bits) => BlockCodec {
                        repr: reprs[b],
                        tq: Some(
                            TurboQuantCodec::new(
                                *len,
                                TurboQuantConfig {
                                    bits,
                                    mode: TurboQuantMode::InnerProduct,
                                    seed: 1000 + b as u64,
                                    rotation: RotationKind::Hadamard,
                                },
                            )
                            .unwrap(),
                        ),
                    },
                    r => BlockCodec { repr: r, tq: None },
                })
                .collect()
        };
        let encode_row = |codecs: &[BlockCodec], row: &[f32]| -> Vec<Encoded> {
            blocks
                .iter()
                .enumerate()
                .map(|(b, (start, len))| {
                    let seg = &row[*start..*start + *len];
                    match codecs[b].repr {
                        Repr::Fp16 => {
                            Encoded::Fp16(seg.iter().map(|&x| round_to_fp16(x)).collect())
                        }
                        Repr::Fp8 => {
                            let (mn, mx) = seg
                                .iter()
                                .fold((f32::INFINITY, f32::NEG_INFINITY), |(mn, mx), &x| {
                                    (mn.min(x), mx.max(x))
                                });
                            let alpha = (mx - mn) / 255.0;
                            let q = seg
                                .iter()
                                .map(|&x| {
                                    if alpha == 0.0 {
                                        0u8
                                    } else {
                                        (((x - mn) / alpha + 0.5) as i32).clamp(0, 255) as u8
                                    }
                                })
                                .collect();
                            Encoded::Fp8 {
                                q,
                                alpha,
                                shift: mn,
                            }
                        }
                        Repr::Tq(_) => {
                            Encoded::Tq(codecs[b].tq.as_ref().unwrap().encode(seg).unwrap())
                        }
                    }
                })
                .collect()
        };
        // Partial dot contribution of block b between encoded doc block
        // and query segment (exact for Fp16/Fp8-dequant, TQ estimate
        // for Tq blocks — note TQ IP estimate is for the *segment*
        // inner product, block-local, which is exactly what funnel
        // additive scoring needs).
        let block_dot = |codecs: &[BlockCodec], enc: &[Encoded], b: usize, qseg: &[f32]| -> f64 {
            match (&enc[b], codecs[b].repr) {
                (Encoded::Fp16(v), _) => v
                    .iter()
                    .zip(qseg.iter())
                    .map(|(a, b)| (*a as f64) * (*b as f64))
                    .sum(),
                (Encoded::Fp8 { q, alpha, shift }, _) => q
                    .iter()
                    .zip(qseg.iter())
                    .map(|(&qb, &qv)| ((*alpha * qb as f32 + *shift) as f64) * (qv as f64))
                    .sum(),
                (Encoded::Tq(code), Repr::Tq(_)) => codecs[b]
                    .tq
                    .as_ref()
                    .unwrap()
                    .estimate_dot(code, qseg)
                    .unwrap(),
                _ => unreachable!("encoded/codec mismatch"),
            }
        };

        let exact_top10 = |q: &[f32]| -> Vec<usize> {
            let mut scored: Vec<(f64, usize)> = (0..rows)
                .map(|i| {
                    let d = block_of(i);
                    (
                        q.iter()
                            .zip(d.iter())
                            .map(|(a, b)| (*a as f64) * (*b as f64))
                            .sum(),
                        i,
                    )
                })
                .collect();
            scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            scored.truncate(10);
            scored.into_iter().map(|(_, i)| i).collect()
        };
        let recall = |est: &[usize], exact: &[usize]| -> f64 {
            est.iter().filter(|i| exact.contains(i)).count() as f64 / exact.len() as f64
        };

        // Exact top-10 per eval query, computed once and shared by all
        // presets (plus qrel NDCG@10 of the exact ranking as reference).
        let ndcg_of = |ranked: &[usize], qi: usize| -> f64 {
            let Some(gains) = qrels.get(&qi) else {
                return 0.0;
            };
            let gain_of = |d: usize| {
                gains
                    .iter()
                    .find(|(doc, _)| *doc == d)
                    .map(|(_, g)| *g)
                    .unwrap_or(0.0)
            };
            let dcg: f64 = ranked
                .iter()
                .take(10)
                .enumerate()
                .map(|(r, &d)| gain_of(d) / ((r + 2) as f64).log2())
                .sum();
            let mut ideal: Vec<f64> = gains.iter().map(|(_, g)| *g).collect();
            ideal.sort_by(|a, b| b.total_cmp(a));
            let idcg: f64 = ideal
                .iter()
                .take(10)
                .enumerate()
                .map(|(r, g)| g / ((r + 2) as f64).log2())
                .sum();
            if idcg > 0.0 {
                dcg / idcg
            } else {
                0.0
            }
        };
        let exact_tops: Vec<Vec<usize>> = eval_queries
            .iter()
            .map(|&qi| exact_top10(&queries[qi * dims..(qi + 1) * dims]))
            .collect();
        let exact_ndcg: f64 = eval_queries
            .iter()
            .enumerate()
            .map(|(pos, &qi)| ndcg_of(&exact_tops[pos], qi))
            .sum::<f64>()
            / eval_queries.len() as f64;
        eprintln!(
            "PBQ exact reference: ndcg@10 = {exact_ndcg:.4} over {} queries",
            eval_queries.len()
        );

        // Funnel evaluation for one preset.
        let eval_preset = |label: &str,
                           preset: &[Repr],
                           shortlists: &[usize],
                           exact_tops: &[Vec<usize>]|
         -> (f64, usize) {
            let reprs = reprs_for(preset);
            let codecs = build_codecs(&reprs);
            let encoded: Vec<Vec<Encoded>> = (0..rows)
                .map(|i| encode_row(&codecs, block_of(i)))
                .collect();
            let bytes_per_doc: usize = blocks
                .iter()
                .enumerate()
                .map(|(b, (_, len))| match reprs[b] {
                    Repr::Fp16 => len * 2,
                    Repr::Fp8 => len + 8,
                    Repr::Tq(_) => codecs[b].tq.as_ref().unwrap().packed_len() + 8,
                })
                .sum();
            // Per-row per-block squared norms of the *encoded*
            // representation (drives prefix-cosine denominators).
            let block_norm_sq: Vec<Vec<f64>> = (0..rows)
                .map(|i| {
                    blocks
                        .iter()
                        .enumerate()
                        .map(|(b, _)| match &encoded[i][b] {
                            Encoded::Fp16(v) => v.iter().map(|x| (*x as f64) * (*x as f64)).sum(),
                            Encoded::Fp8 {
                                q: qb,
                                alpha,
                                shift,
                            } => qb
                                .iter()
                                .map(|&x| {
                                    let v = (*alpha * x as f32 + *shift) as f64;
                                    v * v
                                })
                                .sum(),
                            Encoded::Tq(code) => (code.norm as f64) * (code.norm as f64),
                        })
                        .collect()
                })
                .collect();
            let mut total_recall = 0.0f64;
            let mut total_ndcg = 0.0f64;
            let mut survival = vec![0.0f64; blocks.len()];
            let mut lat_ms: Vec<f64> = Vec::with_capacity(eval_queries.len());
            for (qpos, &qi) in eval_queries.iter().enumerate() {
                let funnel_t0 = std::time::Instant::now();
                let q = &queries[qi * dims..(qi + 1) * dims];
                // Funnel with prefix-cosine scoring: at every stage the
                // score is raw_partial_dot / (||doc prefix|| * ||q prefix||)
                // reusing accumulated partial dots and prefix norms.
                let q_prefix_norm = |upto: usize| -> f64 {
                    blocks[..=upto]
                        .iter()
                        .map(|(s, l)| {
                            q[*s..*s + *l]
                                .iter()
                                .map(|x| (*x as f64) * (*x as f64))
                                .sum::<f64>()
                        })
                        .sum::<f64>()
                        .sqrt()
                };
                // (raw_dot, doc_prefix_norm_sq, idx)
                let mut candidates: Vec<(f64, f64, usize)> = (0..rows)
                    .map(|i| {
                        (
                            block_dot(
                                &codecs,
                                &encoded[i],
                                0,
                                &q[blocks[0].0..blocks[0].0 + blocks[0].1],
                            ),
                            block_norm_sq[i][0],
                            i,
                        )
                    })
                    .collect();
                let score_of = |raw: f64, dnsq: f64, qn: f64| -> f64 {
                    let dn = dnsq.sqrt() * qn;
                    if dn > 0.0 {
                        raw / dn
                    } else {
                        0.0
                    }
                };
                let qn0 = q_prefix_norm(0);
                candidates.sort_by(|a, b| {
                    score_of(b.0, b.1, qn0)
                        .total_cmp(&score_of(a.0, a.1, qn0))
                        .then_with(|| a.2.cmp(&b.2))
                });
                if blocks.len() > 1 {
                    candidates.truncate(*shortlists.first().unwrap_or(&2000));
                }
                survival[0] += exact_tops[qpos]
                    .iter()
                    .filter(|i| candidates.iter().any(|c| c.2 == **i))
                    .count() as f64
                    / exact_tops[qpos].len().max(1) as f64;
                for b in 1..blocks.len() {
                    let qn = q_prefix_norm(b);
                    let mut next: Vec<(f64, f64, usize)> = Vec::with_capacity(candidates.len());
                    for (raw, dnsq_prev, i) in candidates.drain(..) {
                        let seg = &q[blocks[b].0..blocks[b].0 + blocks[b].1];
                        let dot = raw + block_dot(&codecs, &encoded[i], b, seg);
                        next.push((dot, dnsq_prev + block_norm_sq[i][b], i));
                    }
                    next.sort_by(|a, b2| {
                        score_of(b2.0, b2.1, qn)
                            .total_cmp(&score_of(a.0, a.1, qn))
                            .then_with(|| a.2.cmp(&b2.2))
                    });
                    if b + 1 < blocks.len() {
                        next.truncate(shortlists.get(b).copied().unwrap_or(200));
                    } else {
                        next.truncate(10);
                    }
                    survival[b] += exact_tops[qpos]
                        .iter()
                        .filter(|i| next.iter().any(|c| c.2 == **i))
                        .count() as f64
                        / exact_tops[qpos].len().max(1) as f64;
                    candidates = next;
                }

                let est: Vec<usize> = candidates.iter().map(|(_, _, i)| *i).collect();
                total_recall += recall(&est, &exact_tops[qpos]);
                total_ndcg += ndcg_of(&est, qi);
                lat_ms.push(funnel_t0.elapsed().as_secs_f64() * 1000.0);
            }
            let mean = total_recall / eval_queries.len() as f64;
            let mean_ndcg = total_ndcg / eval_queries.len() as f64;
            for s in survival.iter_mut() {
                *s /= eval_queries.len() as f64;
            }
            lat_ms.sort_by(|a, b| a.total_cmp(b));
            let p50_ms = lat_ms[lat_ms.len() / 2];
            let mean_ms = lat_ms.iter().sum::<f64>() / lat_ms.len() as f64;
            let rss_mb = std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find(|l| l.starts_with("VmHWM:"))
                        .and_then(|l| l.split_whitespace().nth(1))
                        .and_then(|v| v.parse::<f64>().ok())
                        .map(|kb| kb / 1024.0)
                })
                .unwrap_or(0.0);
            let survival_str: Vec<String> = survival.iter().map(|s| format!("{s:.3}")).collect();
            eprintln!(
                "PBQ {label}: mean recall@10 = {mean:.4} ndcg@10 = {mean_ndcg:.4} (exact {exact_ndcg:.4}) \
                 survival/stage = [{}] funnel p50 = {p50_ms:.1} ms mean = {mean_ms:.1} ms \
                 over {} queries, {bytes_per_doc} B/doc, RSS = {rss_mb:.0} MiB",
                survival_str.join(", "),
                eval_queries.len()
            );
            (mean, bytes_per_doc)
        };

        // Presets mirroring the owner matrix (dims-adapted).
        eval_preset(
            "fp16/fp8/tq4/tq2 (owner example)",
            &[Repr::Fp16, Repr::Fp8, Repr::Tq(4), Repr::Tq(2)],
            &[2000, 200],
            &exact_tops,
        );
        eval_preset(
            "fp16/fp8/tq4/tq4",
            &[Repr::Fp16, Repr::Fp8, Repr::Tq(4), Repr::Tq(4)],
            &[2000, 200],
            &exact_tops,
        );
        eval_preset(
            "fp8/tq4/tq3/tq2",
            &[Repr::Fp8, Repr::Tq(4), Repr::Tq(3), Repr::Tq(2)],
            &[2000, 200],
            &exact_tops,
        );
        eval_preset(
            "tq4/tq3/tq3/tq2",
            &[Repr::Tq(4), Repr::Tq(3), Repr::Tq(3), Repr::Tq(2)],
            &[2000, 200],
            &exact_tops,
        );
        eval_preset(
            "uniform tq3",
            &[Repr::Tq(3), Repr::Tq(3), Repr::Tq(3), Repr::Tq(3)],
            &[2000, 200],
            &exact_tops,
        );
        let _ = rows;
    }
}
