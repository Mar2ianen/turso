//! TurboQuant quantization (T07, experimental).
//!
//! Paper mapping (Zandieh et al., arXiv:2504.19874v1):
//! - MSE stage (Alg. 1, Thm. 1): rotate by Pi, scalar-quantize each
//!   coordinate with the Lloyd-Max codebook for the Beta marginal
//!   f_X(x) = Gamma(d/2)/(sqrt(pi) Gamma((d-1)/2)) (1-x^2)^((d-3)/2)
//!   of a rotated unit vector (Lemma 1); dequantize by Pi^T.
//!   Reference distortions for unit vectors: b=1..4 -> 0.36/0.117/
//!   0.03/0.009. Our codec stores the norm and quantizes the scaled
//!   coordinate y*sqrt(D)/||x|| against the equivalent scaled Beta
//!   codebook, which reduces to the paper form for unit vectors.
//! - IP stage (Alg. 2, Thm. 2, Def. 1 QJL): MSE at b-1 bits, residual
//!   r = x - x_hat, gamma = ||r||, QJL = sign(S r) with S having
//!   i.i.d. N(0,1) entries (NOT orthogonalized), dequantized residual
//!   sqrt(pi/2)/d * gamma * S^T QJL. IP estimator:
//!   <q, x_hat> + sqrt(pi/2)*gamma/d*<S q, QJL>. At b=1 the MSE stage
//!   is null (0 bits). This configuration (Haar Pi + Gaussian S) is
//!   the paper's TurboQuant_prod; Thm. 2 applies to it. (Unbiasedness
//!   of the QJL step itself holds for any Pi independent of S; the
//!   Haar/Beta stage is what makes the MSE and variance bounds of
//!   Thms. 1-2 go through.)
//! - FastTQ variants: Hadamard Pi (padded, sign flips + FWHT) is a
//!   fast approximation of the rotation, used with either the paper
//!   Gaussian QJL (to isolate QJL vs rotation effects) or the legacy
//!   orthogonal residual transform. Paper theorems are NOT claimed
//!   for Hadamard/orthogonal variants; the orthogonal-S estimator
//!   (sqrt(pi/2)*gamma/sqrt(D) scaling) is biased on aligned pairs
//!   (see tests) and is kept only as a FastTQ comparison point.
//!
//! Runtime-only and unwired: no `VectorType` variant, no persistence,
//! no SQL surface in this slice.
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

/// Rotation Pi for the MSE stage. `Dense` is a Haar-distributed
/// orthogonal matrix (QR of a Gaussian matrix with the sign
/// correction that R has a positive diagonal, realized by modified
/// Gram-Schmidt with positive normalization). `Hadamard` is the
/// FastTQ approximation (random sign flips + FWHT, padded to a
/// power of two).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RotationKind {
    Dense,
    Hadamard,
}

/// Residual transform S for the QJL stage (IP mode only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QjlKind {
    /// Paper: S with i.i.d. N(0,1) entries, not orthogonalized;
    /// estimator term sqrt(pi/2)*gamma/d*<Sq, QJL>.
    Gaussian,
    /// Legacy/FastTQ: orthogonal transform (same kind as Pi);
    /// estimator term sqrt(pi/2)*gamma/sqrt(D)*<Sq, QJL>. Not the
    /// paper construction; biased on aligned pairs.
    Orthogonal,
}

#[derive(Clone, Copy, Debug)]
pub struct TurboQuantConfig {
    /// Total bits per coordinate including the QJL bit in IP mode.
    /// Valid range 1..=4 (b=1 in IP mode means a null MSE stage).
    pub bits: u8,
    pub mode: TurboQuantMode,
    pub seed: u64,
    pub rotation: RotationKind,
    pub qjl: QjlKind,
}

impl Default for TurboQuantConfig {
    /// Paper-faithful default: Haar MSE rotation + Gaussian QJL,
    /// 4 total bits. (Pre-paper default was Hadamard; the change is
    /// deliberate — theorems apply to this configuration.)
    fn default() -> Self {
        Self {
            bits: 4,
            mode: TurboQuantMode::InnerProduct,
            seed: 0,
            rotation: RotationKind::Dense,
            qjl: QjlKind::Gaussian,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurboQuantError {
    InvalidDims,
    InvalidBits,
    NonFiniteInput,
    DimensionMismatch,
    MalformedCode,
}

impl std::fmt::Display for TurboQuantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDims => write!(f, "turboquant requires dims >= 8"),
            Self::InvalidBits => write!(f, "turboquant bits must be 1, 2, 3, or 4"),
            Self::NonFiniteInput => write!(f, "turboquant input must be finite"),
            Self::DimensionMismatch => write!(f, "turboquant dimension mismatch"),
            Self::MalformedCode => write!(f, "turboquant code payload malformed"),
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

/// QJL residual transform S (Alg. 2 line 3 / Def. 1): either the
/// paper's Gaussian matrix (i.i.d. N(0,1), square dims x dims, NOT
/// orthogonalized) or a legacy orthogonal transform.
#[derive(Debug)]
enum ResidualTransform {
    Gaussian { matrix: Vec<f32>, dims: usize },
    Orthogonal(Box<Rotation>),
}

impl ResidualTransform {
    fn gaussian(dims: usize, seed: u64) -> Self {
        let mut rng = Rng::new(seed ^ 0x51cd);
        let matrix: Vec<f32> = (0..dims * dims)
            .map(|_| rng.next_gaussian() as f32)
            .collect();
        ResidualTransform::Gaussian { matrix, dims }
    }

    fn output_dims(&self, dims: usize) -> usize {
        match self {
            ResidualTransform::Gaussian { dims: d, .. } => *d,
            ResidualTransform::Orthogonal(r) => r.padded_dims(dims),
        }
    }

    fn apply(&self, x: &[f32], out: &mut Vec<f32>) {
        match self {
            ResidualTransform::Gaussian { matrix, dims } => {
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
            ResidualTransform::Orthogonal(r) => r.apply(x, out),
        }
    }

    /// S^T z into the original dims-space.
    fn apply_transpose(&self, z: &[f32], out: &mut Vec<f32>, dims: usize) {
        match self {
            ResidualTransform::Gaussian { matrix, dims: d } => {
                out.clear();
                out.resize(*d, 0.0);
                for j in 0..*d {
                    let mut acc = 0.0f32;
                    for i in 0..*d {
                        acc += matrix[i * d + j] * z[i];
                    }
                    out[j] = acc;
                }
                out.truncate(dims);
            }
            ResidualTransform::Orthogonal(r) => r.apply_inverse(z, out, dims),
        }
    }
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
    // Lloyd iterations until convergence (max centroid movement
    // < 1e-12), boundaries at midpoints, centroids at cell means.
    for _ in 0..200 {
        let prev = centroids.clone();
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
        let movement = centroids
            .iter()
            .zip(&prev)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f64, f64::max);
        if movement < 1e-12 {
            break;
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

/// Query rotations computed once (Pi*q and S*q) for scanning many
/// codes against a single query without repeating the O(d^2) work.
#[derive(Debug, Clone)]
pub struct PreparedQuery {
    dims: usize,
    rotated: Vec<f32>,
    residual_projected: Vec<f32>,
}

impl PreparedQuery {
    /// Pi*q in the (possibly padded) rotation space.
    pub(crate) fn rotated(&self) -> &[f32] {
        &self.rotated
    }
}

pub struct TurboQuantCodec {
    config: TurboQuantConfig,
    dims: usize,
    padded_dims: usize,
    rotation: Rotation,
    residual_transform: Option<Box<ResidualTransform>>,
    codebook: Vec<f64>,
    stage_bits: u8,
}

#[allow(dead_code)]
impl TurboQuantCodec {
    pub fn new(dims: usize, config: TurboQuantConfig) -> TurboResult<Self> {
        if dims < 8 {
            return Err(TurboQuantError::InvalidDims);
        }
        if !(1..=4).contains(&config.bits) {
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
        let residual_transform = match config.mode {
            TurboQuantMode::Mse => None,
            TurboQuantMode::InnerProduct => Some(Box::new(match config.qjl {
                QjlKind::Gaussian => ResidualTransform::gaussian(dims, config.seed),
                QjlKind::Orthogonal => {
                    ResidualTransform::Orthogonal(Box::new(match config.rotation {
                        RotationKind::Dense => dense_rotation(dims, config.seed ^ 0x71),
                        RotationKind::Hadamard => hadamard_rotation(dims, config.seed ^ 0x71),
                    }))
                }
            })),
        };
        // b=1 in IP mode: the MSE stage is null (Alg. 2 with b-1=0);
        // the single centroid 0 makes x_hat exactly zero.
        let codebook = if stage_bits == 0 {
            vec![0.0]
        } else {
            build_codebook(padded_dims, stage_bits)
        };
        Ok(Self {
            config,
            dims,
            padded_dims,
            rotation,
            residual_transform,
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
        let (residual_norm, qjl_bits) = match &self.residual_transform {
            None => (0.0f32, Vec::new()),
            Some(residual_transform) => {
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
                residual_transform.apply(&residual, &mut z);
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

    fn expected_stage_bytes(&self) -> usize {
        (self.padded_dims * self.stage_bits as usize).div_ceil(8)
    }

    fn expected_qjl_bytes(&self) -> usize {
        match &self.residual_transform {
            None => 0,
            Some(t) => t.output_dims(self.dims).div_ceil(8),
        }
    }

    /// Reject truncated/oversized payloads, non-finite or negative
    /// stored norms, internally inconsistent norm pairs, and nonzero
    /// padding bits in the final packed byte, instead of silently
    /// reading missing bytes as zeros.
    fn validate_code(&self, code: &TurboQuantCode) -> TurboResult<()> {
        if !code.norm.is_finite()
            || !code.residual_norm.is_finite()
            || code.norm < 0.0
            || code.residual_norm < 0.0
        {
            return Err(TurboQuantError::MalformedCode);
        }
        if code.mse_packed.len() != self.expected_stage_bytes() {
            return Err(TurboQuantError::MalformedCode);
        }
        if code.qjl_bits.len() != self.expected_qjl_bytes() {
            return Err(TurboQuantError::MalformedCode);
        }
        // Consistency with what encode() can produce.
        if self.config.mode == TurboQuantMode::Mse && code.residual_norm != 0.0 {
            return Err(TurboQuantError::MalformedCode);
        }
        if code.norm == 0.0 && code.residual_norm != 0.0 {
            return Err(TurboQuantError::MalformedCode);
        }
        if code.norm > 0.0 && code.residual_norm > 4.0 * code.norm {
            return Err(TurboQuantError::MalformedCode);
        }
        // Padding bits beyond the last code must be zero.
        let check_padding = |packed: &[u8], total_bits: usize| -> bool {
            let used = total_bits % 8;
            if used == 0 || packed.is_empty() {
                return true;
            }
            packed[packed.len() - 1] >> used == 0
        };
        if !check_padding(
            &code.mse_packed,
            self.padded_dims * self.stage_bits as usize,
        ) {
            return Err(TurboQuantError::MalformedCode);
        }
        if !check_padding(
            &code.qjl_bits,
            self.residual_transform
                .as_ref()
                .map_or(0, |t| t.output_dims(self.dims)),
        ) {
            return Err(TurboQuantError::MalformedCode);
        }
        Ok(())
    }

    pub fn decode_mse(&self, code: &TurboQuantCode, out: &mut [f32]) -> TurboResult<()> {
        if out.len() != self.dims {
            return Err(TurboQuantError::DimensionMismatch);
        }
        self.validate_code(code)?;
        let decoded = self.decode_mse_vec(code);
        out.copy_from_slice(&decoded);
        Ok(())
    }

    /// Alg. 2 DeQuant_prod: x_hat_mse + sqrt(pi/2)/d * gamma * S^T QJL
    /// (Gaussian S) or the legacy orthogonal analogue with 1/sqrt(D).
    /// In MSE mode this equals decode_mse.
    pub fn decode_prod(&self, code: &TurboQuantCode, out: &mut [f32]) -> TurboResult<()> {
        if out.len() != self.dims {
            return Err(TurboQuantError::DimensionMismatch);
        }
        self.validate_code(code)?;
        let mut decoded = self.decode_mse_vec(code);
        if let Some(t) = &self.residual_transform {
            let n_out = t.output_dims(self.dims);
            let signs: Vec<f32> = (0..n_out)
                .map(|i| {
                    let bit = code
                        .qjl_bits
                        .get(i / 8)
                        .is_some_and(|byte| byte >> (i % 8) & 1 == 1);
                    if bit {
                        1.0
                    } else {
                        -1.0
                    }
                })
                .collect();
            let mut rec = Vec::new();
            t.apply_transpose(&signs, &mut rec, self.dims);
            let scale = match **t {
                ResidualTransform::Gaussian { .. } => {
                    (std::f64::consts::PI / 2.0).sqrt() * code.residual_norm as f64
                        / self.dims as f64
                }
                ResidualTransform::Orthogonal(_) => {
                    (std::f64::consts::PI / 2.0).sqrt() * code.residual_norm as f64
                        / (n_out as f64).sqrt()
                }
            };
            for (d, r) in decoded.iter_mut().zip(&rec) {
                *d += (scale * *r as f64) as f32;
            }
        }
        out.copy_from_slice(&decoded);
        Ok(())
    }

    /// Precompute Pi*q and S*q once per query (the expensive
    /// rotations), for scanning many codes against one query.
    pub fn prepare_query(&self, query: &[f32]) -> TurboResult<PreparedQuery> {
        if query.len() != self.dims {
            return Err(TurboQuantError::DimensionMismatch);
        }
        if query.iter().any(|v| !v.is_finite()) {
            return Err(TurboQuantError::NonFiniteInput);
        }
        let mut rotated = Vec::new();
        self.rotation.apply(query, &mut rotated);
        let residual_projected = match &self.residual_transform {
            None => Vec::new(),
            Some(t) => {
                let mut v = Vec::new();
                t.apply(query, &mut v);
                v
            }
        };
        Ok(PreparedQuery {
            dims: self.dims,
            rotated,
            residual_projected,
        })
    }

    /// IP estimate against a prepared query: unbiased for Gaussian
    /// QJL (Thm. 2), stage-1 dot in MSE mode, legacy-scaled for
    /// orthogonal QJL. Identical arithmetic to estimate_dot.
    pub fn estimate_dot_prepared(
        &self,
        code: &TurboQuantCode,
        prepared: &PreparedQuery,
    ) -> TurboResult<f64> {
        if prepared.dims != self.dims || prepared.rotated.len() != self.padded_dims {
            return Err(TurboQuantError::DimensionMismatch);
        }
        self.validate_code(code)?;
        let idx_scale = code.norm as f64 / (self.padded_dims as f64).sqrt();
        let indices = unpack_codes(&code.mse_packed, self.padded_dims, self.stage_bits);
        let mut estimate: f64 = indices
            .iter()
            .zip(&prepared.rotated)
            .map(|(&idx, &qv)| self.codebook[idx] * idx_scale * qv as f64)
            .sum();
        if let Some(t) = &self.residual_transform {
            if prepared.residual_projected.len() != t.output_dims(self.dims) {
                return Err(TurboQuantError::DimensionMismatch);
            }
            let mut sign_sum = 0.0f64;
            for (i, &v) in prepared.residual_projected.iter().enumerate() {
                let bit = code
                    .qjl_bits
                    .get(i / 8)
                    .is_some_and(|byte| byte >> (i % 8) & 1 == 1);
                sign_sum += if bit { v as f64 } else { -(v as f64) };
            }
            // Paper (Gaussian S): sqrt(pi/2)*gamma/d*<Sq,signs>.
            // Legacy orthogonal S: sqrt(pi/2)*gamma/sqrt(D)*<Sq,signs>.
            let scale = match **t {
                ResidualTransform::Gaussian { .. } => 1.0 / self.dims as f64,
                ResidualTransform::Orthogonal(_) => 1.0 / (t.output_dims(self.dims) as f64).sqrt(),
            };
            estimate +=
                (std::f64::consts::PI / 2.0).sqrt() * code.residual_norm as f64 * sign_sum * scale;
        }
        Ok(estimate)
    }

    /// IP estimate: prepares the query rotations on every call;
    /// prefer prepare_query + estimate_dot_prepared for scans.
    pub fn estimate_dot(&self, code: &TurboQuantCode, query: &[f32]) -> TurboResult<f64> {
        let prepared = self.prepare_query(query)?;
        self.estimate_dot_prepared(code, &prepared)
    }

    /// Packed code bytes excluding the two f32 norms (8 B/vector,
    /// charged separately in any bit-budget comparison). Padding to
    /// the Hadamard size is included in the count.
    pub fn packed_len(&self) -> usize {
        self.expected_stage_bytes() + self.expected_qjl_bytes()
    }

    /// Lloyd-Max centroids (stage-codebook values on the scaled
    /// coordinate axis). Crate-internal: for ADC table builders.
    pub(crate) fn codebook(&self) -> &[f64] {
        &self.codebook
    }

    pub(crate) fn padded_dims(&self) -> usize {
        self.padded_dims
    }
}

/// Experimental safe-SIMD backend (feature `simd-lib`): same math
/// and contracts as the hand-written kernels below, implemented
/// with archmage capability tokens + magetypes vector types (no
/// `unsafe` in this module). The hand-written AVX2 backend remains
/// the default and the A/B baseline; this module is an opt-in
/// alternative evaluated against it (see T07 report).
#[cfg(feature = "simd-lib")]
mod simd_lib_backend {
    use archmage::prelude::*;

    /// Float widening dot over the whole slice (any length):
    /// magetypes generic kernel compiled per tier (NEON, WASM
    /// SIMD128, scalar). On x86-64 the intrinsics tiers below are
    /// used instead (the generic widening chain measured ~1.65x
    /// slower than the hand kernel; see T07 report). Bytes/qv are
    /// paired to min length by the caller contract (zip semantics
    /// of the scalar oracle).
    #[cfg(not(target_arch = "x86_64"))]
    #[attune(_*_t, define(f32x4, u8x16))]
    pub(super) fn fp8_dot_impl(token: Token, bytes: &[u8], qv: &[f32]) -> f32 {
        // f32x4 lanes because u16x8 widens only by halves to u32x4
        // and magetypes has no u32x4 join; i32x4::to_f32x4 is the
        // conversion endpoint (values 0..=255 stay positive).
        let (bc, _bt) = u8x16::partition_slice_t(token, bytes);
        let (qc, _qt) = f32x4::partition_slice_t(token, qv);
        let zero = f32x4::zero_t(token);
        let (mut acc0, mut acc1, mut acc2, mut acc3) = (zero, zero, zero, zero);
        for (i, b) in bc.iter().enumerate() {
            let bvec = u8x16::load_t(token, b);
            let lo = bvec.widen_low();
            let hi = bvec.widen_high();
            acc0 += lo.widen_low().bitcast_i32x4().to_f32x4() * f32x4::load_t(token, &qc[4 * i]);
            acc1 +=
                lo.widen_high().bitcast_i32x4().to_f32x4() * f32x4::load_t(token, &qc[4 * i + 1]);
            acc2 +=
                hi.widen_low().bitcast_i32x4().to_f32x4() * f32x4::load_t(token, &qc[4 * i + 2]);
            acc3 +=
                hi.widen_high().bitcast_i32x4().to_f32x4() * f32x4::load_t(token, &qc[4 * i + 3]);
        }
        let mut sum = acc0.reduce_add() + acc1.reduce_add() + acc2.reduce_add() + acc3.reduce_add();
        for i in (bc.len() * 16)..bytes.len() {
            sum += bytes[i] as f32 * qv[i];
        }
        sum
    }

    /// Float widening dot, AVX2 tier via safe intrinsics
    /// (arbitrary length; scalar tail). Same instruction sequence
    /// as the hand-written kernel.
    #[cfg(target_arch = "x86_64")]
    #[attune(import_intrinsics)]
    pub(super) fn fp8_dot_v3_t(_token: X64V3Token, bytes: &[u8], qv: &[f32]) -> f32 {
        // 16-byte chunks: safe loadl wants a full [u8; 16]; widen
        // low half directly and high half via a 64-bit lane shuffle.
        let mut acc = _mm256_setzero_ps();
        let mut bch = bytes.chunks_exact(16);
        let mut qch = qv.chunks_exact(16);
        for (b, q) in bch.by_ref().zip(qch.by_ref()) {
            let barr: &[u8; 16] = b.try_into().unwrap();
            let qarr: &[f32; 16] = q.try_into().unwrap();
            let v = _mm_loadu_si128(barr);
            let lo = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(v));
            let hi = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_shuffle_epi32(v, 0x4e)));
            let qlo: &[f32; 8] = qarr[..8].try_into().unwrap();
            let qhi: &[f32; 8] = qarr[8..].try_into().unwrap();
            acc = _mm256_fmadd_ps(lo, _mm256_loadu_ps(qlo), acc);
            acc = _mm256_fmadd_ps(hi, _mm256_loadu_ps(qhi), acc);
        }
        let mut buf = [0.0f32; 8];
        _mm256_storeu_ps(&mut buf, acc);
        let mut sum: f32 = buf.iter().sum();
        for (b, q) in bch.remainder().iter().zip(qch.remainder().iter()) {
            sum += *b as f32 * q;
        }
        sum
    }

    /// Float widening dot, AVX-512 tier (16 lanes per step).
    #[cfg(all(target_arch = "x86_64", feature = "simd_lib_avx512"))]
    #[attune(import_intrinsics)]
    pub(super) fn fp8_dot_v4_t(_token: X64V4Token, bytes: &[u8], qv: &[f32]) -> f32 {
        let mut acc = _mm512_setzero_ps();
        let mut bch = bytes.chunks_exact(16);
        let mut qch = qv.chunks_exact(16);
        for (b, q) in bch.by_ref().zip(qch.by_ref()) {
            let barr: &[u8; 16] = b.try_into().unwrap();
            let qarr: &[f32; 16] = q.try_into().unwrap();
            let bf = _mm512_cvtepi32_ps(_mm512_cvtepu8_epi32(_mm_loadu_si128(barr)));
            acc = _mm512_fmadd_ps(bf, _mm512_loadu_ps(qarr), acc);
        }
        let mut buf = [0.0f32; 16];
        _mm512_storeu_ps(&mut buf, acc);
        let mut sum: f32 = buf.iter().sum();
        for (b, q) in bch.remainder().iter().zip(qch.remainder().iter()) {
            sum += *b as f32 * q;
        }
        sum
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) fn fp8_dot_scalar_t(_token: ScalarToken, bytes: &[u8], qv: &[f32]) -> f32 {
        super::fp8_dot_scalar(bytes, qv)
    }

    pub(super) fn fp8_dot_lib(bytes: &[u8], qv: &[f32]) -> f32 {
        let n = bytes.len().min(qv.len());
        #[cfg(target_arch = "x86_64")]
        {
            attuned!(
                fp8_dot(&bytes[..n], &qv[..n]),
                [_v4(cfg(simd_lib_avx512)), _v3, _scalar]
            )
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            attuned!(fp8_dot_impl(&bytes[..n], &qv[..n]))
        }
    }

    /// Integer maddubs dot, AVX2 tier via safe intrinsics
    /// (identical instruction sequence to the hand-written kernel;
    /// loads take references). Contract: exactly 128 elements
    /// (dispatcher-enforced, as with the hand-written kernel).
    #[cfg(target_arch = "x86_64")]
    #[attune(import_intrinsics)]
    pub(super) fn fp8_dot_int_v3_t(_token: X64V3Token, bytes: &[u8], qint: &[i8]) -> i32 {
        debug_assert_eq!(bytes.len(), 128);
        debug_assert_eq!(qint.len(), 128);
        let mut acc = _mm256_setzero_si256();
        let ones = _mm256_set1_epi16(1);
        for base in (0..128).step_by(32) {
            let barr: &[u8; 32] = bytes[base..base + 32].try_into().unwrap();
            let qarr: &[i8; 32] = qint[base..base + 32].try_into().unwrap();
            let bv = _mm256_loadu_si256(barr);
            let qv = _mm256_loadu_si256(qarr);
            let pairs = _mm256_maddubs_epi16(bv, qv);
            let quad = _mm256_madd_epi16(pairs, ones);
            acc = _mm256_add_epi32(acc, quad);
        }
        let mut buf = [0i32; 8];
        _mm256_storeu_si256(&mut buf, acc);
        buf.iter().sum()
    }

    /// Integer maddubs dot, AVX-512 tier (512-bit maddubs/madd).
    #[cfg(all(target_arch = "x86_64", feature = "simd_lib_avx512"))]
    #[attune(import_intrinsics)]
    pub(super) fn fp8_dot_int_v4_t(_token: X64V4Token, bytes: &[u8], qint: &[i8]) -> i32 {
        debug_assert_eq!(bytes.len(), 128);
        debug_assert_eq!(qint.len(), 128);
        let mut acc = _mm512_setzero_si512();
        let ones = _mm512_set1_epi16(1);
        for base in (0..128).step_by(64) {
            let barr: &[u8; 64] = bytes[base..base + 64].try_into().unwrap();
            let qarr: &[i8; 64] = qint[base..base + 64].try_into().unwrap();
            let bv = _mm512_loadu_si512(barr);
            let qv = _mm512_loadu_si512(qarr);
            let pairs = _mm512_maddubs_epi16(bv, qv);
            let quad = _mm512_madd_epi16(pairs, ones);
            acc = _mm512_add_epi32(acc, quad);
        }
        let mut buf = [0i32; 16];
        _mm512_storeu_si512(&mut buf, acc);
        buf.iter().sum()
    }

    pub(super) fn fp8_dot_int_scalar_t(_token: ScalarToken, bytes: &[u8], qint: &[i8]) -> i32 {
        super::fp8_dot_int_scalar(bytes, qint)
    }

    pub(super) fn fp8_dot_int_lib(bytes: &[u8], qint: &[i8]) -> i32 {
        // Intrinsics bodies are fixed-128 and maddubs saturates
        // beyond |q| <= 63: preserve the scalar dispatcher's
        // any-length/any-value semantics outside the proved range.
        if bytes.len() != 128 || qint.len() != 128 || !qint.iter().all(|x| (-63..=63).contains(x)) {
            return turso_vector_simd::u8_i8_dot(bytes, qint);
        }
        attuned!(
            fp8_dot_int(bytes, qint),
            [_v4(cfg(simd_lib_avx512)), _v3, _scalar]
        )
    }
}

/// FP8-head dot kernels shared by the PBQ fast scan and the
/// persistent blockwise store. Runtime-dispatched: AVX2 widening
/// (float) and AVX2 maddubs/madd (integer, query pre-quantized to
/// i8 at +-63 so i16 pair sums cannot saturate:
/// 2*255*63 = 32130 < 32767); scalar fallback everywhere else.
/// With feature `simd-lib`, dispatch goes to the safe library
/// backend in `simd_lib_backend` instead (same contracts/math).
// FP8 block dot: sum(qb_i * qv_i) over 128 coords.
// Runtime-dispatched: AVX-512F / AVX2 widening conversion,
// scalar fallback (correct on all targets).
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum DotMode {
    Scalar,
    Avx2,
    // AVX-512 widening is mechanical once stable stdarch
    // AVX-512 intrinsics land (currently unstable here).
}
pub(crate) fn dot_mode() -> DotMode {
    // Reflects the active production backend (turso_vector_simd
    // under the default build, archmage under `simd-lib`): both
    // expose an AVX2-class tier on x86-64 with FMA.
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            return DotMode::Avx2;
        }
    }
    DotMode::Scalar
}
#[inline]
pub(crate) fn fp8_dot_scalar(bytes: &[u8], qv: &[f32]) -> f32 {
    let mut acc = 0.0f32;
    for (b, v) in bytes.iter().zip(qv.iter()) {
        acc += *b as f32 * v;
    }
    acc
}
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
// Legacy hand-written kernel: retained as the A/B baseline for
// the turso_vector_simd crate until review accepts the boundary
// crate as the sole production path. Not called by dispatchers.
#[allow(dead_code)]
pub(crate) unsafe fn fp8_dot_avx2(bytes: &[u8], qv: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    // SAFETY (caller contract): exactly 128 elements in both
    // slices; dispatchers enforce this before calling.
    debug_assert_eq!(bytes.len(), 128);
    debug_assert_eq!(qv.len(), 128);
    unsafe {
        let mut acc = _mm256_setzero_ps();
        for k in 0..4 {
            let q_chunk = _mm256_loadu_ps(qv.as_ptr().add(k * 8));
            // interleave handling: load 8 bytes -> 8 epi32 -> 8 ps
            let b8 = _mm_loadl_epi64(bytes.as_ptr().add(k * 8) as *const __m128i);
            let widened = _mm256_cvtepu8_epi32(b8);
            let bf = _mm256_cvtepi32_ps(widened);
            acc = _mm256_fmadd_ps(bf, q_chunk, acc);
        }
        // remaining 96 coords in 32-byte groups
        for base in (32..128).step_by(32) {
            for k in 0..4 {
                let q_chunk = _mm256_loadu_ps(qv.as_ptr().add(base + k * 8));
                let b8 = _mm_loadl_epi64(bytes.as_ptr().add(base + k * 8) as *const __m128i);
                let widened = _mm256_cvtepu8_epi32(b8);
                let bf = _mm256_cvtepi32_ps(widened);
                acc = _mm256_fmadd_ps(bf, q_chunk, acc);
            }
        }
        let mut buf = [0.0f32; 8];
        _mm256_storeu_ps(buf.as_mut_ptr(), acc);
        buf.iter().sum()
    }
}
#[cfg(feature = "simd-lib")]
#[inline]
pub(crate) fn fp8_dot(bytes: &[u8], qv: &[f32], _mode: DotMode) -> f32 {
    simd_lib_backend::fp8_dot_lib(bytes, qv)
}

#[cfg(not(feature = "simd-lib"))]
#[inline]
pub(crate) fn fp8_dot(bytes: &[u8], qv: &[f32], _mode: DotMode) -> f32 {
    // Production path delegates to the dependency-free
    // turso_vector_simd crate (narrow unsafe boundary, fixed-array
    // specialized kernels, scalar fallback). The hand-written
    // AVX2 kernels below are retained as the A/B baseline for
    // review (microbench compares both) and are not called here.
    if bytes.len() == 128 && qv.len() == 128 {
        let ba: &[u8; 128] = bytes.try_into().expect("len checked");
        let qa: &[f32; 128] = qv.try_into().expect("len checked");
        turso_vector_simd::fp8_dot_128(ba, qa)
    } else {
        turso_vector_simd::fp8_dot(bytes, qv)
    }
}

// Inline LSB-first code extraction (no allocation).
#[inline]
pub(crate) fn extract(packed: &[u8], bitpos: usize, bits: u8) -> usize {
    let byte = bitpos >> 3;
    let off = bitpos & 7;
    let mut v = (packed[byte] as u32 >> off) as usize;
    if off + bits as usize > 8 {
        v |= (packed[byte + 1] as u32).wrapping_shl((8 - off) as u32) as usize;
    }
    v & ((1usize << bits) - 1)
}

// Integer FP8-head dot: query segment quantized to i8
// (scale = max|q|/63 so maddubs i16 pair sums cannot
// saturate: max |pair| = 2*255*63 = 32130 < 32767).
// dot_i32 = sum(qb_i * qint_i); raw ~= alpha*s_q*dot_i32
//   + shift*sum(q). Quality impact measured vs float mode.
#[inline]
pub(crate) fn fp8_dot_int_scalar(bytes: &[u8], qint: &[i8]) -> i32 {
    let mut acc: i32 = 0;
    for (b, v) in bytes.iter().zip(qint.iter()) {
        acc += *b as i32 * *v as i32;
    }
    acc
}
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
// Legacy A/B baseline; see fp8_dot_avx2.
#[allow(dead_code)]
pub(crate) unsafe fn fp8_dot_int_avx2(bytes: &[u8], qint: &[i8]) -> i32 {
    use std::arch::x86_64::*;
    // SAFETY (caller contract): exactly 128 elements; see fp8_dot.
    debug_assert_eq!(bytes.len(), 128);
    debug_assert_eq!(qint.len(), 128);
    unsafe {
        let mut acc = _mm256_setzero_si256();
        let ones = _mm256_set1_epi16(1);
        for base in (0..128).step_by(32) {
            let bv = _mm256_loadu_si256(bytes.as_ptr().add(base) as *const __m256i);
            let qv = _mm256_loadu_si256(qint.as_ptr().add(base) as *const __m256i);
            let pairs = _mm256_maddubs_epi16(bv, qv);
            let quad = _mm256_madd_epi16(pairs, ones);
            acc = _mm256_add_epi32(acc, quad);
        }
        let mut buf = [0i32; 8];
        _mm256_storeu_si256(buf.as_mut_ptr() as *mut __m256i, acc);
        buf.iter().sum()
    }
}
#[cfg(feature = "simd-lib")]
#[inline]
pub(crate) fn fp8_dot_int(bytes: &[u8], qint: &[i8], _mode: DotMode) -> i32 {
    simd_lib_backend::fp8_dot_int_lib(bytes, qint)
}

#[cfg(not(feature = "simd-lib"))]
#[inline]
pub(crate) fn fp8_dot_int(bytes: &[u8], qint: &[i8], _mode: DotMode) -> i32 {
    // Same delegation as fp8_dot: the crate's QuantizedQuery8 type
    // carries the |q| <= 63 invariant the maddubs path needs;
    // values produced by quantize_query_i8 always satisfy it.
    if bytes.len() == 128 && qint.len() == 128 {
        let ba: &[u8; 128] = bytes.try_into().expect("len checked");
        let qa: &[i8; 128] = qint.try_into().expect("len checked");
        if let Some(qq) = turso_vector_simd::QuantizedQuery8::try_from_i8(*qa) {
            return turso_vector_simd::u8_i8_dot_128(ba, &qq);
        }
    }
    turso_vector_simd::u8_i8_dot(bytes, qint)
}
/// Build the invariant-carrying quantized query once per scan
/// (hot paths must use this + `fp8_dot_int_prepared`, not the
/// per-row validating `fp8_dot_int`). Precondition: `q.len() <= 128`.
pub(crate) fn prepare_int_query(q: &[f32]) -> (turso_vector_simd::QuantizedQuery8, f64) {
    assert!(q.len() <= 128, "prepare_int_query requires len <= 128");
    turso_vector_simd::QuantizedQuery8::quantize_i8_63(q).expect("len <= 128 checked above")
}

/// Integer dot against a pre-validated quantized query (no
/// per-row bound validation). Dispatches like `fp8_dot_int`.
pub(crate) fn fp8_dot_int_prepared(
    bytes: &[u8; 128],
    q: &turso_vector_simd::QuantizedQuery8,
) -> i32 {
    #[cfg(feature = "simd-lib")]
    {
        simd_lib_backend::fp8_dot_int_lib(bytes, q.as_array())
    }
    #[cfg(not(feature = "simd-lib"))]
    {
        turso_vector_simd::u8_i8_dot_128(bytes, q)
    }
}

pub(crate) fn quantize_query_i8(qseg: &[f32]) -> ([i8; 128], f32) {
    // Contract: qseg.len() <= 128 (the output is a fixed 128-wide
    // array). Longer inputs are a caller bug; never index past it.
    debug_assert!(qseg.len() <= 128, "quantize_query_i8 requires len <= 128");
    // Finite-only maximum (NaN ignored by f32::max; +-Inf saturates
    // after clamping); ratio in f64 so subnormal maxima do not
    // divide by an underflowed-to-zero scale. The returned f32
    // scale can still underflow to 0 for subnormal-only inputs —
    // production paths use prepare_int_query (f64 scale) instead.
    let mx = qseg
        .iter()
        .filter(|v| v.is_finite())
        .fold(0.0f64, |a, v| a.max((*v as f64).abs()));
    let scale = if mx > 0.0 { mx / 63.0 } else { 1.0 };
    let mut out = [0i8; 128];
    for (i, v) in qseg.iter().take(128).enumerate() {
        out[i] = (*v as f64 / scale).round().clamp(-63.0, 63.0) as i8;
    }
    (out, scale as f32)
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
            qjl: QjlKind::Gaussian,
        }
    }

    fn config_qjl(
        bits: u8,
        mode: TurboQuantMode,
        rotation: RotationKind,
        qjl: QjlKind,
        seed: u64,
    ) -> TurboQuantConfig {
        TurboQuantConfig {
            bits,
            mode,
            seed,
            rotation,
            qjl,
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
            // Gaussian QJL is dims x dims (384 sign bits), not padded.
            (4, TurboQuantMode::InnerProduct, 512 * 3 / 8 + 384 / 8),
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
        // Paper-consistent bound instead of "must beat stage-1 RMSE":
        // QJL trades biased shrinkage for variance. On random pairs
        // (true dot ~0) the unbiased correction *adds* variance
        // (~gamma^2 * (pi/2)/d per Thm. 2), so RMSE can exceed the
        // biased stage-1 estimator while slope/aligned calibration
        // is exact. Measured with Gaussian S: ip rmse 0.0194 vs
        // stage-1 0.0147, slope 1.022, aligned 0.9975. Thm. 2 fine-
        // grained D_prod(b=3) ~ 0.18/d = 4.7e-4 -> RMSE ~0.022.
        assert!(
            rmse(&ip_errors) < 0.03,
            "IP rmse {} exceeds Thm.2 scale",
            rmse(&ip_errors)
        );
        let _ = rmse(&stage1_errors);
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
    fn haar_qr_sign_convention() {
        // Dense rotation = QR of the seeded Gaussian matrix with
        // positive R diagonal (sign-corrected QR, Haar-distributed).
        let dims = 64usize;
        let mut rng = Rng::new(7u64 ^ 0xd1ce);
        let mut cols: Vec<Vec<f64>> = vec![vec![0.0; dims]; dims];
        for col in cols.iter_mut() {
            for v in col.iter_mut() {
                *v = rng.next_gaussian();
            }
        }
        let codec = TurboQuantCodec::new(
            dims,
            config_qjl(
                2,
                TurboQuantMode::Mse,
                RotationKind::Dense,
                QjlKind::Gaussian,
                7,
            ),
        )
        .unwrap();
        let Rotation::Dense { matrix: q, .. } = &codec.rotation else {
            panic!("dense expected");
        };
        let mut max_lower = 0.0f64;
        let mut min_diag = f64::INFINITY;
        let mut max_orth = 0.0f64;
        for i in 0..dims {
            for j in 0..dims {
                let qtg: f64 = (0..dims).map(|k| q[k * dims + i] as f64 * cols[j][k]).sum();
                if i > j {
                    max_lower = max_lower.max(qtg.abs());
                }
                if i == j {
                    min_diag = min_diag.min(qtg);
                }
                let qtq: f64 = (0..dims)
                    .map(|k| q[k * dims + i] as f64 * q[k * dims + j] as f64)
                    .sum();
                let expect = if i == j { 1.0 } else { 0.0 };
                max_orth = max_orth.max((qtq - expect).abs());
            }
        }
        assert!(max_lower < 1e-5, "R lower triangle {max_lower}");
        assert!(
            min_diag > 0.0,
            "R diagonal must be positive, min {min_diag}"
        );
        assert!(max_orth < 1e-5, "Q^T Q - I max {max_orth}");
    }

    #[test]
    fn gaussian_qjl_matrix_properties() {
        // Paper S: i.i.d. N(0,1), explicitly NOT orthogonalized.
        let dims = 128usize;
        let codec = TurboQuantCodec::new(
            dims,
            config_qjl(
                3,
                TurboQuantMode::InnerProduct,
                RotationKind::Dense,
                QjlKind::Gaussian,
                11,
            ),
        )
        .unwrap();
        let Some(t) = &codec.residual_transform else {
            panic!("ip mode has residual transform");
        };
        let ResidualTransform::Gaussian { matrix: s, .. } = &**t else {
            panic!("gaussian expected");
        };
        let mean: f64 = s.iter().map(|v| *v as f64).sum::<f64>() / s.len() as f64;
        let var: f64 = s
            .iter()
            .map(|v| {
                let d = *v as f64 - mean;
                d * d
            })
            .sum::<f64>()
            / s.len() as f64;
        assert!(mean.abs() < 0.03, "S entry mean {mean}");
        assert!((var - 1.0).abs() < 0.05, "S entry var {var}");
        let mut fro = 0.0f64;
        for i in 0..dims {
            for j in 0..dims {
                let v: f64 = (0..dims)
                    .map(|k| s[k * dims + i] as f64 * s[k * dims + j] as f64)
                    .sum::<f64>()
                    / dims as f64;
                let expect = if i == j { 1.0 } else { 0.0 };
                fro += (v - expect) * (v - expect);
            }
        }
        // Orthogonal S would give ~0; Gaussian S gives O(sqrt(d)).
        assert!(fro.sqrt() > 5.0, "||S^T S/d - I||_F = {}", fro.sqrt());
    }

    #[test]
    fn paper_codebook_centroids() {
        // Scaled (u = y*sqrt(d)) Lloyd-Max centroids vs the paper's
        // unit-coordinate values sqrt(2/pi) and {0.453, 1.51}.
        let cb1 = build_codebook(768, 1);
        assert!((cb1[0] + 0.7979).abs() < 0.01, "b1 lo {}", cb1[0]);
        assert!((cb1[1] - 0.7979).abs() < 0.01, "b1 hi {}", cb1[1]);
        let cb2 = build_codebook(768, 2);
        let expect = [-1.51, -0.453, 0.453, 1.51];
        for (c, e) in cb2.iter().zip(&expect) {
            assert!((c - e).abs() < 0.03, "b2 centroid {c} vs {e}");
        }
    }

    #[test]
    fn mse_distortion_matches_theorem1() {
        // Unit vectors, Haar rotation: paper Thm. 1 fine-grained
        // distortions 0.36 / 0.117 / 0.03 / 0.009 for b=1..4.
        let dims = 384usize;
        let expect = [
            (1u8, 0.365, 0.03),
            (2, 0.117, 0.02),
            (3, 0.03, 0.012),
            (4, 0.009, 0.0035),
        ];
        for (b, center, tol) in expect {
            let codec = TurboQuantCodec::new(
                dims,
                config_qjl(
                    b,
                    TurboQuantMode::Mse,
                    RotationKind::Dense,
                    QjlKind::Gaussian,
                    3,
                ),
            )
            .unwrap();
            let mut sum = 0.0;
            for s in 0..32u64 {
                let x = pseudo_random_unit(dims, 7000 + s);
                let code = codec.encode(&x).unwrap();
                let mut out = vec![0.0f32; dims];
                codec.decode_mse(&code, &mut out).unwrap();
                sum += x
                    .iter()
                    .zip(&out)
                    .map(|(a, c)| {
                        let d = *a as f64 - *c as f64;
                        d * d
                    })
                    .sum::<f64>();
            }
            let mean = sum / 32.0;
            assert!(
                (mean - center).abs() < tol,
                "b={b} distortion {mean} vs paper {center} +- {tol}"
            );
        }
    }

    #[test]
    fn multiseed_ip_unbiased_and_bounded() {
        // Fixed (x, q) pairs; expectation over independent codec
        // seeds (Pi and S redrawn). Gaussian-QJL configs must be
        // unbiased within Monte-Carlo error for any Pi independent
        // of S. The Thm. 2 variance bound sqrt(3) pi^2 ||y||^2/d/4^b
        // is asserted only for Haar Pi; for Hadamard Pi there is no
        // such theorem, so a loose empirical sanity bound is used.
        let dims = 128usize;
        let x0 = pseudo_random_unit(dims, 4242);
        let other = pseudo_random_unit(dims, 777);
        let proj: f64 = x0
            .iter()
            .zip(&other)
            .map(|(a, b)| *a as f64 * *b as f64)
            .sum();
        let mut qo: Vec<f32> = other
            .iter()
            .zip(&x0)
            .map(|(a, b)| a - (proj as f32) * b)
            .collect();
        let n: f64 = qo.iter().map(|v| (*v as f64).powi(2)).sum::<f64>().sqrt();
        qo.iter_mut().for_each(|v| *v = (*v as f64 / n) as f32);
        let pairs: [(&str, Vec<f32>); 3] = [
            ("aligned", x0.clone()),
            ("orthogonal", qo.clone()),
            (
                "mid",
                x0.iter()
                    .zip(&qo)
                    .map(|(a, b)| (0.6 * *a as f64 + 0.8 * *b as f64) as f32)
                    .collect(),
            ),
        ];
        let configs: [(&str, RotationKind, u8); 5] = [
            ("haar+gauss b1", RotationKind::Dense, 1),
            ("haar+gauss b2", RotationKind::Dense, 2),
            ("haar+gauss b3", RotationKind::Dense, 3),
            ("haar+gauss b4", RotationKind::Dense, 4),
            ("had+gauss b3", RotationKind::Hadamard, 3),
        ];
        const NSEEDS: usize = 48;
        for (cname, rot, bits) in configs {
            let bound = (3.0f64).sqrt() * std::f64::consts::PI.powi(2)
                / dims as f64
                / 4f64.powi(bits as i32);
            for (pname, q) in &pairs {
                let truth: f64 = x0
                    .iter()
                    .zip(q.iter())
                    .map(|(a, b)| *a as f64 * *b as f64)
                    .sum();
                let mut ests = Vec::with_capacity(NSEEDS);
                for seed in 0..NSEEDS as u64 {
                    let codec = TurboQuantCodec::new(
                        dims,
                        config_qjl(
                            bits,
                            TurboQuantMode::InnerProduct,
                            rot,
                            QjlKind::Gaussian,
                            seed,
                        ),
                    )
                    .unwrap();
                    let code = codec.encode(&x0).unwrap();
                    ests.push(codec.estimate_dot(&code, q).unwrap());
                }
                let mean = ests.iter().sum::<f64>() / NSEEDS as f64;
                let var = ests.iter().map(|e| (e - mean).powi(2)).sum::<f64>() / NSEEDS as f64;
                let se = var.sqrt() / (NSEEDS as f64).sqrt();
                assert!(
                    (mean - truth).abs() <= (3.5 * se).max(0.01),
                    "{cname} pair {pname}: bias {} > 3.5SE {} (truth {truth})",
                    mean - truth,
                    se
                );
                let var_limit = if rot == RotationKind::Dense {
                    bound * 1.75
                } else {
                    bound * 4.0
                };
                assert!(
                    var <= var_limit,
                    "{cname} pair {pname}: var {var:e} > limit {var_limit:e}"
                );
            }
        }
    }

    #[test]
    fn hadamard_qjl_sparse_counterexample() {
        // Axis vector x = q = e1, b=1 (null MSE stage, r = x).
        // Hadamard S = D*FWHT/sqrt(d) maps e1 to a flat +-1/sqrt(d)
        // vector, so <Sq, sign(Sr)> = sqrt(d) for EVERY seed and the
        // legacy orthogonal estimator is identically sqrt(pi/2)
        // instead of 1: a +25% bias no seed can fix. Haar escapes
        // (dense spread), and Gaussian S (paper) is unbiased for
        // both rotations. This isolates the fault to Hadamard S.
        let dims = 128usize;
        let mut e1 = vec![0.0f32; dims];
        e1[0] = 1.0;
        let run = |rot: RotationKind, qjl: QjlKind| -> Vec<f64> {
            (0..32u64)
                .map(|seed| {
                    let codec = TurboQuantCodec::new(
                        dims,
                        config_qjl(1, TurboQuantMode::InnerProduct, rot, qjl, seed),
                    )
                    .unwrap();
                    let code = codec.encode(&e1).unwrap();
                    codec.estimate_dot(&code, &e1).unwrap()
                })
                .collect()
        };
        let had_orth = run(RotationKind::Hadamard, QjlKind::Orthogonal);
        for e in &had_orth {
            assert!(*e > 1.15, "had+orth e1 estimate {e} should be ~sqrt(pi/2)");
        }
        let haar_orth = run(RotationKind::Dense, QjlKind::Orthogonal);
        let haar_orth_mean = haar_orth.iter().sum::<f64>() / haar_orth.len() as f64;
        // Haar expectation is 1 + O(1/d) (E||sphere||_1 constant);
        // 0.03 is ~2.5 Monte-Carlo SE at 32 seeds.
        assert!(
            (haar_orth_mean - 1.002).abs() < 0.03,
            "haar+orth mean {haar_orth_mean}"
        );
        // At b=1 the MSE stage is null, so Pi plays no role here:
        // this arm isolates S (Gaussian rescues both rotations).
        for rot in [RotationKind::Dense, RotationKind::Hadamard] {
            let g = run(rot, QjlKind::Gaussian);
            let m = g.iter().sum::<f64>() / g.len() as f64;
            assert!(
                (m - 1.0).abs() < 0.06,
                "{rot:?}+gauss e1 mean {m} must be near 1"
            );
        }
    }

    #[test]
    fn prepared_query_matches_estimate_dot() {
        let dims = 100usize;
        let x = pseudo_random_unit(dims, 606);
        let q = pseudo_random_unit(dims, 707);
        let configs: [(RotationKind, QjlKind, TurboQuantMode, u8); 5] = [
            (
                RotationKind::Dense,
                QjlKind::Gaussian,
                TurboQuantMode::InnerProduct,
                3,
            ),
            (
                RotationKind::Dense,
                QjlKind::Orthogonal,
                TurboQuantMode::InnerProduct,
                2,
            ),
            (
                RotationKind::Hadamard,
                QjlKind::Gaussian,
                TurboQuantMode::InnerProduct,
                4,
            ),
            (
                RotationKind::Hadamard,
                QjlKind::Orthogonal,
                TurboQuantMode::InnerProduct,
                1,
            ),
            (
                RotationKind::Hadamard,
                QjlKind::Gaussian,
                TurboQuantMode::Mse,
                3,
            ),
        ];
        for (rot, qjl, mode, bits) in configs {
            let codec = TurboQuantCodec::new(dims, config_qjl(bits, mode, rot, qjl, 17)).unwrap();
            let code = codec.encode(&x).unwrap();
            let direct = codec.estimate_dot(&code, &q).unwrap();
            let prepared = codec.prepare_query(&q).unwrap();
            let via = codec.estimate_dot_prepared(&code, &prepared).unwrap();
            assert_eq!(direct, via, "prepared arithmetic must match exactly");
        }
        // Mismatched prepared query (other dims) and bad inputs.
        let codec = TurboQuantCodec::new(
            dims,
            config_qjl(
                3,
                TurboQuantMode::InnerProduct,
                RotationKind::Dense,
                QjlKind::Gaussian,
                17,
            ),
        )
        .unwrap();
        let code = codec.encode(&x).unwrap();
        let other_codec = TurboQuantCodec::new(
            64,
            config_qjl(
                3,
                TurboQuantMode::InnerProduct,
                RotationKind::Dense,
                QjlKind::Gaussian,
                17,
            ),
        )
        .unwrap();
        let foreign = other_codec
            .prepare_query(&pseudo_random_unit(64, 1))
            .unwrap();
        assert!(matches!(
            codec.estimate_dot_prepared(&code, &foreign),
            Err(TurboQuantError::DimensionMismatch)
        ));
        assert!(matches!(
            codec.prepare_query(&[0.0; 99]),
            Err(TurboQuantError::DimensionMismatch)
        ));
        let mut bad_q = q;
        bad_q[0] = f32::NAN;
        assert!(matches!(
            codec.prepare_query(&bad_q),
            Err(TurboQuantError::NonFiniteInput)
        ));
    }

    #[test]
    fn oracle_differential_encode_decode_ip() {
        // f64 reference implementing Alg. 1/2 formulas directly from
        // the paper. All matrices/codebook are regenerated from the
        // constructors (catches codec wiring/storage bugs); the
        // constructions themselves are verified separately by
        // haar_qr_sign_convention and gaussian_qjl_matrix_properties.
        // Index/sign agreement allows fp-boundary flips (codec
        // rotates in f32, oracle in f64): mismatches are counted.
        fn mat_of(rot: &Rotation, dims: usize) -> Vec<Vec<f64>> {
            match rot {
                Rotation::Dense { matrix, .. } => (0..dims)
                    .map(|i| {
                        (0..dims)
                            .map(|j| matrix[i * dims + j] as f64)
                            .collect::<Vec<f64>>()
                    })
                    .collect(),
                Rotation::Hadamard { signs, padded } => {
                    let p = *padded;
                    let mut m = vec![vec![0.0f64; dims]; p];
                    for col in 0..dims {
                        let mut v = vec![0.0f64; p];
                        v[col] = signs[col] as f64;
                        let mut len = 1;
                        while len < p {
                            for chunk in v.chunks_mut(len * 2) {
                                for i in 0..len {
                                    let (u, w) = (chunk[i], chunk[i + len]);
                                    chunk[i] = u + w;
                                    chunk[i + len] = u - w;
                                }
                            }
                            len *= 2;
                        }
                        let sc = 1.0 / (p as f64).sqrt();
                        for row in 0..p {
                            m[row][col] = v[row] * sc;
                        }
                    }
                    m
                }
            }
        }
        let dims = 100usize;
        let x: Vec<f32> = pseudo_random_unit(dims, 31415)
            .iter()
            .map(|v| v * 3.5)
            .collect();
        let q = pseudo_random_unit(dims, 27182);
        let configs: [(RotationKind, QjlKind, TurboQuantMode, u8); 7] = [
            (
                RotationKind::Dense,
                QjlKind::Gaussian,
                TurboQuantMode::InnerProduct,
                1,
            ),
            (
                RotationKind::Dense,
                QjlKind::Gaussian,
                TurboQuantMode::InnerProduct,
                2,
            ),
            (
                RotationKind::Dense,
                QjlKind::Gaussian,
                TurboQuantMode::InnerProduct,
                3,
            ),
            (
                RotationKind::Dense,
                QjlKind::Orthogonal,
                TurboQuantMode::InnerProduct,
                3,
            ),
            (
                RotationKind::Hadamard,
                QjlKind::Gaussian,
                TurboQuantMode::InnerProduct,
                3,
            ),
            (
                RotationKind::Hadamard,
                QjlKind::Orthogonal,
                TurboQuantMode::InnerProduct,
                4,
            ),
            (
                RotationKind::Dense,
                QjlKind::Gaussian,
                TurboQuantMode::Mse,
                3,
            ),
        ];
        for (rot, qjl, mode, bits) in configs {
            let codec = TurboQuantCodec::new(dims, config_qjl(bits, mode, rot, qjl, 99)).unwrap();
            let code = codec.encode(&x).unwrap();
            let fresh_pi = match rot {
                RotationKind::Dense => dense_rotation(dims, 99),
                RotationKind::Hadamard => hadamard_rotation(dims, 99),
            };
            let pi = mat_of(&fresh_pi, dims);
            let pdims = pi.len();
            assert_eq!(codec.padded_dims, pdims);
            let stage_bits = match mode {
                TurboQuantMode::Mse => bits,
                TurboQuantMode::InnerProduct => bits - 1,
            };
            let codebook_ref: Vec<f64> = if stage_bits == 0 {
                vec![0.0]
            } else {
                build_codebook(pdims, stage_bits)
            };
            assert_eq!(codebook_ref, codec.codebook, "codebook wiring");
            let norm: f64 = x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>().sqrt();
            let scale = if norm > 0.0 {
                (pdims as f64).sqrt() / norm
            } else {
                0.0
            };
            // Reference indices by linear nearest-centroid scan.
            let ref_idx: Vec<usize> = pi
                .iter()
                .map(|row| {
                    let y: f64 =
                        row.iter().zip(&x).map(|(a, b)| a * *b as f64).sum::<f64>() * scale;
                    let mut best = 0usize;
                    let mut bd = f64::INFINITY;
                    for (ci, c) in codebook_ref.iter().enumerate() {
                        let d = (y - c).abs();
                        if d < bd {
                            bd = d;
                            best = ci;
                        }
                    }
                    best
                })
                .collect();
            let got_idx = {
                let mut out = Vec::with_capacity(pdims);
                for i in 0..pdims {
                    let mut c = 0usize;
                    for b in 0..stage_bits as usize {
                        let bit = i * stage_bits as usize + b;
                        if code
                            .mse_packed
                            .get(bit / 8)
                            .is_some_and(|byte| byte >> (bit % 8) & 1 == 1)
                        {
                            c |= 1 << b;
                        }
                    }
                    out.push(c);
                }
                out
            };
            let idx_mismatch = got_idx.iter().zip(&ref_idx).filter(|(a, b)| a != b).count();
            assert!(
                idx_mismatch <= 2,
                "indices {rot:?} {qjl:?} {mode:?} b={bits}: {idx_mismatch} mismatches"
            );
            // Inverse path checked against x_hat from the codec's own
            // indices (exact), independent of boundary flips above.
            let yscale = norm / (pdims as f64).sqrt();
            let yhat: Vec<f64> = got_idx
                .iter()
                .map(|&idx| codebook_ref[idx] * yscale)
                .collect();
            let x_hat: Vec<f64> = (0..dims)
                .map(|j| (0..pdims).map(|i| pi[i][j] * yhat[i]).sum())
                .collect();
            let mut out = vec![0.0f32; dims];
            codec.decode_mse(&code, &mut out).unwrap();
            for (a, b) in out.iter().zip(&x_hat) {
                assert!((*a as f64 - b).abs() < 1e-3, "decode_mse {a} vs {b}");
            }
            if mode == TurboQuantMode::InnerProduct {
                let r: Vec<f64> = x.iter().zip(&x_hat).map(|(a, b)| *a as f64 - b).collect();
                let gamma: f64 = r.iter().map(|v| v * v).sum::<f64>().sqrt();
                assert!(
                    (code.residual_norm as f64 - gamma).abs() < 1e-4 * gamma.max(1.0),
                    "gamma {} vs {gamma}",
                    code.residual_norm
                );
                // Reference S matrix, regenerated from constructors.
                let s_mat: Vec<Vec<f64>> = match qjl {
                    QjlKind::Gaussian => {
                        let fresh = ResidualTransform::gaussian(dims, 99);
                        let ResidualTransform::Gaussian { matrix, .. } = &fresh else {
                            panic!()
                        };
                        (0..dims)
                            .map(|i| {
                                (0..dims)
                                    .map(|j| matrix[i * dims + j] as f64)
                                    .collect::<Vec<f64>>()
                            })
                            .collect()
                    }
                    QjlKind::Orthogonal => {
                        let fresh = match rot {
                            RotationKind::Dense => dense_rotation(dims, 99 ^ 0x71),
                            RotationKind::Hadamard => hadamard_rotation(dims, 99 ^ 0x71),
                        };
                        mat_of(&fresh, dims)
                    }
                };
                let sdims = s_mat.len();
                let ref_signs: Vec<bool> = s_mat
                    .iter()
                    .map(|row| row.iter().zip(&r).map(|(a, b)| a * b).sum::<f64>() >= 0.0)
                    .collect();
                let sign_mismatch = ref_signs
                    .iter()
                    .enumerate()
                    .filter(|(i, &expected)| {
                        let bit = code
                            .qjl_bits
                            .get(i / 8)
                            .is_some_and(|byte| byte >> (i % 8) & 1 == 1);
                        bit != expected
                    })
                    .count();
                assert!(
                    sign_mismatch <= 1,
                    "qjl signs {rot:?} {qjl:?} b={bits}: {sign_mismatch} mismatches"
                );
                let scale_qjl = match qjl {
                    QjlKind::Gaussian => (std::f64::consts::PI / 2.0).sqrt() * gamma / dims as f64,
                    QjlKind::Orthogonal => {
                        (std::f64::consts::PI / 2.0).sqrt() * gamma / (sdims as f64).sqrt()
                    }
                };
                let mut ref_prod = x_hat.clone();
                for (j, rp) in ref_prod.iter_mut().enumerate() {
                    let s: f64 = (0..sdims)
                        .map(|i| s_mat[i][j] * if ref_signs[i] { 1.0 } else { -1.0 })
                        .sum();
                    *rp += scale_qjl * s;
                }
                codec.decode_prod(&code, &mut out).unwrap();
                for (a, b) in out.iter().zip(&ref_prod) {
                    assert!((*a as f64 - b).abs() < 5e-3, "decode_prod {a} vs {b}");
                }
                let sq: Vec<f64> = s_mat
                    .iter()
                    .map(|row| row.iter().zip(&q).map(|(a, b)| a * *b as f64).sum())
                    .collect();
                let ref_ip: f64 = x_hat
                    .iter()
                    .zip(&q)
                    .map(|(a, b)| a * *b as f64)
                    .sum::<f64>()
                    + scale_qjl
                        * sq.iter()
                            .zip(&ref_signs)
                            .map(|(v, s)| if *s { *v } else { -*v })
                            .sum::<f64>();
                let est = codec.estimate_dot(&code, &q).unwrap();
                assert!(
                    (est - ref_ip).abs() < 2e-3,
                    "estimate_dot {est} vs oracle {ref_ip}"
                );
                codec.decode_prod(&code, &mut out).unwrap();
                let via_decode: f64 = out.iter().zip(&q).map(|(a, b)| *a as f64 * *b as f64).sum();
                assert!(
                    (est - via_decode).abs() < 1e-3,
                    "est {est} vs decode {via_decode}"
                );
            }
        }
    }

    #[test]
    fn fp8_dot_kernels_match_scalar() {
        // Dispatched (AVX2 where present) float and integer FP8-head
        // dots must agree with the scalar references.
        let mut rng = Rng::new(777);
        let mode = dot_mode();
        for _ in 0..64 {
            let bytes: Vec<u8> = (0..128).map(|_| (rng.next_f64() * 256.0) as u8).collect();
            let qv: Vec<f32> = (0..128).map(|_| rng.next_gaussian() as f32 * 0.1).collect();
            let a = fp8_dot_scalar(&bytes, &qv);
            let b = fp8_dot(&bytes, &qv, mode);
            assert!((a - b).abs() < 1e-3 * a.abs().max(1.0), "float {a} vs {b}");
            let (qint, _s) = quantize_query_i8(&qv);
            assert!(qint.iter().all(|v| (-63..=63).contains(v)));
            let ia = fp8_dot_int_scalar(&bytes, &qint);
            let ib = fp8_dot_int(&bytes, &qint, mode);
            assert_eq!(ia, ib, "int dot {ia} vs {ib}");
        }
        // Non-128 lengths must take the scalar path (the AVX2
        // kernels read exactly 128 elements; regression test for
        // the out-of-bounds read when head coords != 128).
        for len in [1usize, 7, 64, 100, 127, 129, 256] {
            let bytes: Vec<u8> = (0..len).map(|_| (rng.next_f64() * 256.0) as u8).collect();
            let qv: Vec<f32> = (0..len).map(|_| rng.next_gaussian() as f32 * 0.1).collect();
            let a = fp8_dot_scalar(&bytes, &qv);
            let b = fp8_dot(&bytes, &qv, mode);
            assert!(
                (a - b).abs() < 1e-3 * a.abs().max(1.0),
                "len={len} float {a} vs {b}"
            );
            let qint: Vec<i8> = (0..len)
                .map(|_| (rng.next_f64() * 127.0) as i8 - 63)
                .collect();
            assert_eq!(
                fp8_dot_int_scalar(&bytes, &qint),
                fp8_dot_int(&bytes, &qint, mode),
                "len={len} int dot"
            );
        }
        // extract() vs unpack_codes on random packed data.
        let idx: Vec<usize> = (0..100).map(|i| (i * 7) % 16).collect();
        let packed = pack_codes(&idx, 4);
        for (i, &expect) in idx.iter().enumerate() {
            assert_eq!(extract(&packed, i * 4, 4), expect);
        }
    }

    /// Library-backend differential tests (feature `simd-lib`):
    /// arbitrary lengths vs scalar oracle, edge values, and exact
    /// worst-case maddubs saturation patterns (pair sums bounded
    /// by 2*255*63 = 32130 < i16::MAX by the +-63 query scaling).
    #[cfg(feature = "simd-lib")]
    #[test]
    fn simd_lib_differential() {
        let mut rng = Rng::new(424242);
        let mode = dot_mode();
        for len in [
            0usize, 1, 7, 8, 15, 16, 17, 31, 32, 63, 64, 127, 129, 255, 256, 300,
        ] {
            let bytes: Vec<u8> = (0..len).map(|_| (rng.next_f64() * 256.0) as u8).collect();
            let qv: Vec<f32> = (0..len).map(|_| rng.next_gaussian() as f32).collect();
            let expect = fp8_dot_scalar(&bytes, &qv);
            let got = fp8_dot(&bytes, &qv, mode);
            let scale: f32 = bytes
                .iter()
                .zip(&qv)
                .map(|(b, q)| (*b as f32 * q).abs())
                .sum();
            assert!(
                (got - expect).abs() <= 1e-3 * scale.max(1.0),
                "len={len} float {got} vs {expect}"
            );
        }
        // Edge byte/query values at len 128.
        for (bval, qval) in [
            (0u8, 0.0f32),
            (255, 1.0),
            (255, -2.5),
            (1, 1e30),
            (255, -1e-30),
        ] {
            let bytes = vec![bval; 128];
            let qv = vec![qval; 128];
            let expect = fp8_dot_scalar(&bytes, &qv);
            let got = fp8_dot(&bytes, &qv, mode);
            let tol = 1e-3 * expect.abs().max(1.0);
            assert!(
                (got - expect).abs() <= tol,
                "edge b={bval} q={qval}: {got} vs {expect}"
            );
        }
        // Integer dot saturation worst cases (exact i32 equality).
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
            (
                (0..128).map(|i| (i * 37 % 256) as u8).collect(),
                vec![-63i8; 128],
            ),
        ];
        for (bytes, qint) in &cases {
            let expect = fp8_dot_int_scalar(bytes, qint);
            let got = fp8_dot_int(bytes, qint, mode);
            assert_eq!(got, expect, "int saturation case");
        }
        // Random len-128 int cases.
        for _ in 0..32 {
            let bytes: Vec<u8> = (0..128).map(|_| (rng.next_f64() * 256.0) as u8).collect();
            let qint: Vec<i8> = (0..128)
                .map(|_| (rng.next_f64() * 127.0) as i8 - 63)
                .collect();
            assert_eq!(
                fp8_dot_int(&bytes, &qint, mode),
                fp8_dot_int_scalar(&bytes, &qint)
            );
        }
    }

    #[cfg(feature = "simd-lib")]
    #[test]
    #[ignore = "microbench probe: prints ns/op for lib vs hand-written kernels"]
    fn fp8_dot_microbench() {
        // Rotating rows + black_box'd index prevent the compiler
        // from hoisting the (identical-input) kernel calls.
        let mut rng = Rng::new(99);
        let nrows = 1024usize;
        let mut rows_b: Vec<u8> = Vec::with_capacity(nrows * 128);
        let mut rows_q: Vec<f32> = Vec::with_capacity(nrows * 128);
        let mut rows_qi: Vec<i8> = Vec::with_capacity(nrows * 128);
        for _ in 0..nrows * 128 {
            rows_b.push((rng.next_f64() * 256.0) as u8);
            rows_q.push(rng.next_gaussian() as f32);
            rows_qi.push((rng.next_f64() * 127.0) as i8 - 63);
        }
        let iters = 200_000u32;
        let mode = dot_mode();
        let row = |i: u32| -> (usize, usize) {
            let r = std::hint::black_box(i) as usize % nrows;
            (r * 128, (r + 1) * 128)
        };
        let t0 = std::time::Instant::now();
        let mut acc = 0.0f32;
        for i in 0..iters {
            let (a, b) = row(i);
            acc += fp8_dot(&rows_b[a..b], &rows_q[a..b], mode);
        }
        let lib_f = t0.elapsed().as_secs_f64() * 1e9 / iters as f64;
        let mut acc2 = 0.0f32;
        #[cfg(target_arch = "x86_64")]
        let t0 = std::time::Instant::now();
        #[cfg(target_arch = "x86_64")]
        for i in 0..iters {
            let (a, b) = row(i);
            acc2 += unsafe { fp8_dot_avx2(&rows_b[a..b], &rows_q[a..b]) };
        }
        #[cfg(target_arch = "x86_64")]
        let hand_f = t0.elapsed().as_secs_f64() * 1e9 / iters as f64;
        #[cfg(not(target_arch = "x86_64"))]
        let hand_f = f64::NAN;
        let t0 = std::time::Instant::now();
        let mut acc3 = 0i32;
        for i in 0..iters {
            let (a, b) = row(i);
            acc3 += fp8_dot_int(&rows_b[a..b], &rows_qi[a..b], mode);
        }
        let lib_i = t0.elapsed().as_secs_f64() * 1e9 / iters as f64;
        let mut acc4 = 0i32;
        #[cfg(target_arch = "x86_64")]
        let t0 = std::time::Instant::now();
        #[cfg(target_arch = "x86_64")]
        for i in 0..iters {
            let (a, b) = row(i);
            acc4 += unsafe { fp8_dot_int_avx2(&rows_b[a..b], &rows_qi[a..b]) };
        }
        #[cfg(target_arch = "x86_64")]
        let hand_i = t0.elapsed().as_secs_f64() * 1e9 / iters as f64;
        #[cfg(not(target_arch = "x86_64"))]
        let hand_i = f64::NAN;
        eprintln!(
            "MICRO float128 lib={lib_f:.1}ns hand={hand_f:.1}ns | int128 lib={lib_i:.1}ns hand={hand_i:.1}ns (acc {acc} {acc2} {acc3} {acc4})"
        );
    }

    #[test]
    #[ignore = "A/B microbench: turso_vector_simd crate vs hand-written AVX2 kernels"]
    fn simd_crate_vs_hand_microbench() {
        let mut rng = Rng::new(31337);
        let nrows = 1024usize;
        let mut rows_b: Vec<u8> = Vec::with_capacity(nrows * 128);
        let mut rows_q: Vec<f32> = Vec::with_capacity(nrows * 128);
        let mut rows_qi: Vec<i8> = Vec::with_capacity(nrows * 128);
        for _ in 0..nrows * 128 {
            rows_b.push((rng.next_f64() * 256.0) as u8);
            rows_q.push(rng.next_gaussian() as f32);
            rows_qi.push((rng.next_f64() * 127.0) as i8 - 63);
        }
        let iters = 200_000u32;
        let row = |i: u32| -> (usize, usize) {
            let r = std::hint::black_box(i) as usize % nrows;
            (r * 128, (r + 1) * 128)
        };
        // crate float/int
        let t0 = std::time::Instant::now();
        let mut acc = 0.0f32;
        for i in 0..iters {
            let (a, b) = row(i);
            let ba: &[u8; 128] = rows_b[a..b].try_into().unwrap();
            let qa: &[f32; 128] = rows_q[a..b].try_into().unwrap();
            acc += turso_vector_simd::fp8_dot_128(ba, qa);
        }
        let crate_f = t0.elapsed().as_secs_f64() * 1e9 / iters as f64;
        let t0 = std::time::Instant::now();
        let mut acc3 = 0i32;
        // One prepared query for the whole loop (production shape:
        // validation is per-query, not per-row).
        let qq =
            turso_vector_simd::QuantizedQuery8::try_from_i8(rows_qi[..128].try_into().unwrap())
                .unwrap();
        for i in 0..iters {
            let (a, b) = row(i);
            let ba: &[u8; 128] = rows_b[a..b].try_into().unwrap();
            acc3 += turso_vector_simd::u8_i8_dot_128(ba, &qq);
        }
        let crate_i = t0.elapsed().as_secs_f64() * 1e9 / iters as f64;
        #[cfg(target_arch = "x86_64")]
        {
            let t0 = std::time::Instant::now();
            let mut acc2 = 0.0f32;
            for i in 0..iters {
                let (a, b) = row(i);
                acc2 += unsafe { fp8_dot_avx2(&rows_b[a..b], &rows_q[a..b]) };
            }
            let hand_f = t0.elapsed().as_secs_f64() * 1e9 / iters as f64;
            let t0 = std::time::Instant::now();
            let mut acc4 = 0i32;
            for i in 0..iters {
                let (a, b) = row(i);
                acc4 += unsafe { fp8_dot_int_avx2(&rows_b[a..b], &rows_qi[a..b]) };
            }
            let hand_i = t0.elapsed().as_secs_f64() * 1e9 / iters as f64;
            eprintln!(
                "MICRO2 crate float={crate_f:.1}ns hand={hand_f:.1}ns | crate int={crate_i:.1}ns hand={hand_i:.1}ns (acc {acc} {acc2} {acc3} {acc4})"
            );
        }
        #[cfg(not(target_arch = "x86_64"))]
        eprintln!("MICRO2 crate float={crate_f:.1}ns hand=n/a | crate int={crate_i:.1}ns hand=n/a");
    }

    #[test]
    fn pack_unpack_property() {
        let mut rng = Rng::new(2024);
        for bits in [1u8, 2, 3, 4] {
            for count in [1usize, 7, 8, 9, 100, 127, 1000] {
                let idx: Vec<usize> = (0..count)
                    .map(|_| (rng.next_f64() * (1usize << bits) as f64) as usize)
                    .collect();
                let packed = pack_codes(&idx, bits);
                assert_eq!(packed.len(), (count * bits as usize).div_ceil(8));
                assert_eq!(
                    unpack_codes(&packed, count, bits),
                    idx,
                    "b={bits} n={count}"
                );
            }
        }
        // bits=0 (null MSE stage) packs to nothing and unpacks to zeros.
        assert!(pack_codes(&[0usize; 10], 0).is_empty());
        assert_eq!(unpack_codes(&[], 10, 0), vec![0usize; 10]);
    }

    #[test]
    fn malformed_and_edge_cases() {
        let dims = 64usize;
        let codec = TurboQuantCodec::new(
            dims,
            config_qjl(
                3,
                TurboQuantMode::InnerProduct,
                RotationKind::Dense,
                QjlKind::Gaussian,
                5,
            ),
        )
        .unwrap();
        let x = pseudo_random_unit(dims, 1);
        let code = codec.encode(&x).unwrap();
        let q = pseudo_random_unit(dims, 2);
        let mut out = vec![0.0f32; dims];

        // Truncated / oversized payloads are rejected, not zero-read.
        let mut bad = TurboQuantCode {
            norm: code.norm,
            residual_norm: code.residual_norm,
            mse_packed: code.mse_packed[..code.mse_packed.len() - 1].to_vec(),
            qjl_bits: code.qjl_bits.clone(),
        };
        assert!(matches!(
            codec.decode_mse(&bad, &mut out),
            Err(TurboQuantError::MalformedCode)
        ));
        assert!(matches!(
            codec.estimate_dot(&bad, &q),
            Err(TurboQuantError::MalformedCode)
        ));
        bad.mse_packed = code.mse_packed.clone();
        bad.qjl_bits.pop();
        assert!(matches!(
            codec.decode_prod(&bad, &mut out),
            Err(TurboQuantError::MalformedCode)
        ));
        bad.qjl_bits = code.qjl_bits.clone();
        bad.qjl_bits.push(0);
        assert!(matches!(
            codec.estimate_dot(&bad, &q),
            Err(TurboQuantError::MalformedCode)
        ));
        bad.norm = f32::NAN;
        bad.qjl_bits = code.qjl_bits.clone();
        assert!(matches!(
            codec.estimate_dot(&bad, &q),
            Err(TurboQuantError::MalformedCode)
        ));
        bad.norm = code.norm;
        bad.residual_norm = -1.0;
        assert!(matches!(
            codec.decode_prod(&bad, &mut out),
            Err(TurboQuantError::MalformedCode)
        ));
        // Internally inconsistent norm pairs and padding bits.
        let mut bad2 = TurboQuantCode {
            norm: 0.0,
            residual_norm: 1.0,
            mse_packed: code.mse_packed.clone(),
            qjl_bits: code.qjl_bits.clone(),
        };
        assert!(matches!(
            codec.estimate_dot(&bad2, &q),
            Err(TurboQuantError::MalformedCode)
        ));
        bad2.norm = code.norm;
        bad2.residual_norm = 99.0 * code.norm.max(1.0);
        assert!(matches!(
            codec.decode_prod(&bad2, &mut out),
            Err(TurboQuantError::MalformedCode)
        ));
        // Padding bits: 100 dims x 3 bits = 300 bits in 38 bytes.
        let codec100 = TurboQuantCodec::new(
            100,
            config_qjl(
                3,
                TurboQuantMode::Mse,
                RotationKind::Dense,
                QjlKind::Gaussian,
                5,
            ),
        )
        .unwrap();
        let x100 = pseudo_random_unit(100, 7);
        let mut c100 = codec100.encode(&x100).unwrap();
        let mut out100 = vec![0.0f32; 100];
        codec100.decode_mse(&c100, &mut out100).unwrap();
        if let Some(last) = c100.mse_packed.last_mut() {
            *last |= 0x80;
        }
        assert!(matches!(
            codec100.decode_mse(&c100, &mut out100),
            Err(TurboQuantError::MalformedCode)
        ));

        // Zero vector round-trips to exact zero; estimates are zero.
        let zero = vec![0.0f32; dims];
        let zcode = codec.encode(&zero).unwrap();
        codec.decode_prod(&zcode, &mut out).unwrap();
        assert!(out.iter().all(|v| *v == 0.0));
        assert_eq!(codec.estimate_dot(&zcode, &q).unwrap(), 0.0);

        // Sparse (axis), anisotropic and scaled inputs stay finite.
        let mut axis = vec![0.0f32; dims];
        axis[3] = -2.5;
        for v in [&axis, &x] {
            let c = codec.encode(v).unwrap();
            codec.decode_prod(&c, &mut out).unwrap();
            assert!(out.iter().all(|v| v.is_finite()));
            assert!(codec.estimate_dot(&c, &q).unwrap().is_finite());
        }
        let aniso: Vec<f32> = (0..dims)
            .map(|i| x[i] * (1.0f32).powf(i as f32 * 0.05))
            .collect();
        let c = codec.encode(&aniso).unwrap();
        codec.decode_prod(&c, &mut out).unwrap();
        assert!(out.iter().all(|v| v.is_finite()));

        // Non-finite query rejected; b=1 modes encode/decode fine.
        let mut bad_q = q.clone();
        bad_q[0] = f32::INFINITY;
        assert!(matches!(
            codec.estimate_dot(&code, &bad_q),
            Err(TurboQuantError::NonFiniteInput)
        ));
        for mode in [TurboQuantMode::Mse, TurboQuantMode::InnerProduct] {
            let c1 = TurboQuantCodec::new(
                dims,
                config_qjl(1, mode, RotationKind::Hadamard, QjlKind::Gaussian, 9),
            )
            .unwrap();
            let cc = c1.encode(&x).unwrap();
            c1.decode_prod(&cc, &mut out).unwrap();
            assert!(c1.estimate_dot(&cc, &q).unwrap().is_finite());
        }
    }

    /// Corpus recall evaluation (legacy slice-1 harness; retained
    /// for comparison with earlier logs). NOTE: since the paper-QJL
    /// commit, `config()` defaults to Gaussian QJL, so numbers after
    /// that commit are not comparable to pre-commit logs. The §3
    /// retrieval matrix test is the successor measurement.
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
    /// Uniform full-vector retrieval matrix on a MIRACL dump
    /// (768-d): FP32 exact reference, FP16, FP8-minmax, scalar Q4,
    /// TurboQuant MSE/Prod (original Haar+Gaussian and FastTQ
    /// Hadamard variants) at matched budgets. Metrics per config:
    /// recall@10 vs exact, 1@10 (exact NN inside approx top-10),
    /// NDCG@10 / MRR@10 / relevance-recall@10 vs qrels. Bytes charge
    /// payload + stored norms (MSE +4, Prod +8). Run:
    ///   TURBOQUANT_RETRIEVAL_DIR=<dump> cargo test --release -p turso_core --lib turboquant_retrieval_eval -- --ignored --nocapture
    #[test]
    #[ignore = "needs external corpus dump via TURBOQUANT_RETRIEVAL_DIR"]
    fn turboquant_retrieval_eval() {
        let dir =
            std::env::var_os("TURBOQUANT_RETRIEVAL_DIR").expect("TURBOQUANT_RETRIEVAL_DIR set");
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
        assert!(!eval_queries.is_empty());
        eprintln!(
            "RETRO dims={dims} rows={rows} queries={} eval={}",
            query_rows,
            eval_queries.len()
        );

        const NTHREADS: usize = 6;
        // Parallel-over-queries scorer: closure maps a query slice to
        // its top-10 doc indices.
        fn score_queries<F: Fn(&[f32]) -> Vec<usize> + Sync>(
            corpus_rows: usize,
            dims: usize,
            queries: &[f32],
            eval_queries: &[usize],
            score_one: F,
        ) -> Vec<Vec<usize>> {
            let chunks: Vec<&[usize]> = eval_queries
                .chunks(eval_queries.len().div_ceil(NTHREADS))
                .collect();
            let results: Vec<Vec<Vec<usize>>> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunks
                    .iter()
                    .map(|chunk| {
                        let score_one = &score_one;
                        scope.spawn(move || {
                            chunk
                                .iter()
                                .map(|&qi| score_one(&queries[qi * dims..(qi + 1) * dims]))
                                .collect::<Vec<Vec<usize>>>()
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let _ = corpus_rows;
            results.into_iter().flatten().collect()
        }
        fn top10_of(mut scored: Vec<(f64, usize)>) -> Vec<usize> {
            scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            scored.truncate(10);
            scored.into_iter().map(|(_, i)| i).collect()
        }
        // Exact FP32 reference tops (f64 oracle dot).
        let exact_score = |q: &[f32]| -> Vec<usize> {
            let scored: Vec<(f64, usize)> = (0..rows)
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
            top10_of(scored)
        };
        let t_exact = std::time::Instant::now();
        let exact_tops = score_queries(rows, dims, &queries, &eval_queries, exact_score);
        eprintln!(
            "RETRO exact computed in {:.1}s",
            t_exact.elapsed().as_secs_f64()
        );

        let report = |label: &str, tops: &[Vec<usize>], bytes_per_doc: usize, secs: f64| {
            let mut recall = 0.0f64;
            let mut hit1 = 0.0f64;
            let mut ndcg_sum = 0.0f64;
            let mut mrr_sum = 0.0f64;
            let mut relrec_sum = 0.0f64;
            for (pos, &qi) in eval_queries.iter().enumerate() {
                let est = &tops[pos];
                let exact = &exact_tops[pos];
                recall +=
                    est.iter().filter(|i| exact.contains(i)).count() as f64 / exact.len() as f64;
                if exact.first().is_some_and(|f| est.contains(f)) {
                    hit1 += 1.0;
                }
                let gains = &qrels[&qi];
                let gain_of = |d: usize| {
                    gains
                        .iter()
                        .find(|(doc, _)| *doc == d)
                        .map(|(_, g)| *g)
                        .unwrap_or(0.0)
                };
                let dcg: f64 = est
                    .iter()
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
                    ndcg_sum += dcg / idcg;
                }
                if let Some(rank) = est.iter().position(|d| gain_of(*d) > 0.0) {
                    mrr_sum += 1.0 / (rank + 1) as f64;
                }
                let rel_docs: std::collections::HashSet<usize> =
                    gains.iter().map(|(d, _)| *d).collect();
                let hits = est.iter().filter(|d| rel_docs.contains(d)).count();
                relrec_sum += hits as f64 / rel_docs.len().max(1) as f64;
            }
            let n = eval_queries.len() as f64;
            eprintln!(
                "RETRO {label}: recall@10={:.4} 1@10={:.4} ndcg@10={:.4} mrr@10={:.4} relrecall@10={:.4} bytes/doc={bytes_per_doc} time={secs:.1}s",
                recall / n,
                hit1 / n,
                ndcg_sum / n,
                mrr_sum / n,
                relrec_sum / n
            );
        };
        report("fp32-exact", &exact_tops, dims * 4, 0.0);

        // Decoded-corpus configs (FP16 / FP8 / scalar Q4).
        let decoded_configs: Vec<(&str, u8, usize)> = vec![
            ("fp16", 16, dims * 2),
            ("fp8-minmax", 8, dims + 8),
            ("scalar-q4", 4, dims.div_ceil(2) + 8),
        ];
        for (label, bits, bpd) in &decoded_configs {
            let t0 = std::time::Instant::now();
            let mut decoded: Vec<f32> = Vec::with_capacity(corpus.len());
            match bits {
                16 => decoded.extend(corpus.iter().map(|&v| round_to_fp16(v))),
                8 | 4 => {
                    let levels = if *bits == 8 { 255.0 } else { 15.0 };
                    for row in corpus.chunks(dims) {
                        let (mut mn, mut mx) = (f32::INFINITY, f32::NEG_INFINITY);
                        for &v in row {
                            mn = mn.min(v);
                            mx = mx.max(v);
                        }
                        let alpha = if mx > mn { (mx - mn) / levels } else { 0.0 };
                        for &v in row {
                            let qv = if alpha == 0.0 {
                                0.0
                            } else {
                                (((v - mn) / alpha).round()).clamp(0.0, levels)
                            };
                            decoded.push(mn + alpha * qv);
                        }
                    }
                }
                _ => unreachable!(),
            }
            let score_dec = |q: &[f32]| -> Vec<usize> {
                let scored: Vec<(f64, usize)> = (0..rows)
                    .map(|i| {
                        let d = &decoded[i * dims..(i + 1) * dims];
                        (
                            q.iter()
                                .zip(d.iter())
                                .map(|(a, b)| (*a as f64) * (*b as f64))
                                .sum(),
                            i,
                        )
                    })
                    .collect();
                top10_of(scored)
            };
            let tops = score_queries(rows, dims, &queries, &eval_queries, score_dec);
            report(label, &tops, *bpd, t0.elapsed().as_secs_f64());
        }

        // TurboQuant configs (uniform full-vector).
        let tq_configs: Vec<(&str, TurboQuantConfig)> = vec![
            (
                "tq-mse2-haar",
                config_qjl(
                    2,
                    TurboQuantMode::Mse,
                    RotationKind::Dense,
                    QjlKind::Gaussian,
                    7,
                ),
            ),
            (
                "tq-mse3-haar",
                config_qjl(
                    3,
                    TurboQuantMode::Mse,
                    RotationKind::Dense,
                    QjlKind::Gaussian,
                    7,
                ),
            ),
            (
                "tq-mse4-haar",
                config_qjl(
                    4,
                    TurboQuantMode::Mse,
                    RotationKind::Dense,
                    QjlKind::Gaussian,
                    7,
                ),
            ),
            (
                "tq-prod2-orig",
                config_qjl(
                    2,
                    TurboQuantMode::InnerProduct,
                    RotationKind::Dense,
                    QjlKind::Gaussian,
                    7,
                ),
            ),
            (
                "tq-prod3-orig",
                config_qjl(
                    3,
                    TurboQuantMode::InnerProduct,
                    RotationKind::Dense,
                    QjlKind::Gaussian,
                    7,
                ),
            ),
            (
                "tq-prod4-orig",
                config_qjl(
                    4,
                    TurboQuantMode::InnerProduct,
                    RotationKind::Dense,
                    QjlKind::Gaussian,
                    7,
                ),
            ),
            (
                "tq-prod3-orig-seed8",
                config_qjl(
                    3,
                    TurboQuantMode::InnerProduct,
                    RotationKind::Dense,
                    QjlKind::Gaussian,
                    8,
                ),
            ),
            (
                "fasttq3-had-orth",
                config_qjl(
                    3,
                    TurboQuantMode::InnerProduct,
                    RotationKind::Hadamard,
                    QjlKind::Orthogonal,
                    7,
                ),
            ),
            (
                "fasttq3-had-gauss",
                config_qjl(
                    3,
                    TurboQuantMode::InnerProduct,
                    RotationKind::Hadamard,
                    QjlKind::Gaussian,
                    7,
                ),
            ),
        ];
        for (label, cfg) in &tq_configs {
            let t0 = std::time::Instant::now();
            let codec = TurboQuantCodec::new(dims, *cfg).unwrap();
            let bpd = codec.packed_len()
                + 4
                + if cfg.mode == TurboQuantMode::InnerProduct {
                    4
                } else {
                    0
                };
            // Parallel encode over row chunks.
            let row_chunks: Vec<usize> = (0..rows).step_by(rows.div_ceil(NTHREADS)).collect();
            let corpus_ref = &corpus;
            let codes_parts: Vec<Vec<TurboQuantCode>> = std::thread::scope(|scope| {
                let handles: Vec<_> = row_chunks
                    .iter()
                    .map(|&start| {
                        let end = (start + rows.div_ceil(NTHREADS)).min(rows);
                        let codec = &codec;
                        scope.spawn(move || {
                            (start..end)
                                .map(|i| {
                                    codec.encode(&corpus_ref[i * dims..(i + 1) * dims]).unwrap()
                                })
                                .collect::<Vec<TurboQuantCode>>()
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let codes: Vec<TurboQuantCode> = codes_parts.into_iter().flatten().collect();
            assert_eq!(codes.len(), rows);
            let t_enc = t0.elapsed().as_secs_f64();
            let score_tq = |q: &[f32]| -> Vec<usize> {
                let prepared = codec.prepare_query(q).unwrap();
                let scored: Vec<(f64, usize)> = codes
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (codec.estimate_dot_prepared(c, &prepared).unwrap(), i))
                    .collect();
                top10_of(scored)
            };
            let tops = score_queries(rows, dims, &queries, &eval_queries, score_tq);
            eprintln!("RETRO {label} encode_s={t_enc:.1}");
            report(label, &tops, bpd, t0.elapsed().as_secs_f64());
        }
    }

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
            /// TurboQuant Prod, legacy orthogonal QJL (FastTQ).
            Tq(u8),
            /// TurboQuant Prod, paper Gaussian QJL.
            TqG(u8),
            /// TurboQuant MSE only (no QJL stage).
            TqM(u8),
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
        let build_codecs = |reprs: &[Repr], seedbase: u64| -> Vec<BlockCodec> {
            blocks
                .iter()
                .enumerate()
                .map(|(b, (_, len))| {
                    let mk = |mode: TurboQuantMode, bits: u8, qjl: QjlKind| {
                        Some(
                            TurboQuantCodec::new(
                                *len,
                                TurboQuantConfig {
                                    bits,
                                    mode,
                                    seed: seedbase + b as u64,
                                    rotation: RotationKind::Hadamard,
                                    qjl,
                                },
                            )
                            .unwrap(),
                        )
                    };
                    match reprs[b] {
                        // Legacy orthogonal QJL: keeps previously
                        // measured PBQ numbers comparable.
                        Repr::Tq(bits) => BlockCodec {
                            repr: reprs[b],
                            tq: mk(TurboQuantMode::InnerProduct, bits, QjlKind::Orthogonal),
                        },
                        Repr::TqG(bits) => BlockCodec {
                            repr: reprs[b],
                            tq: mk(TurboQuantMode::InnerProduct, bits, QjlKind::Gaussian),
                        },
                        Repr::TqM(bits) => BlockCodec {
                            repr: reprs[b],
                            tq: mk(TurboQuantMode::Mse, bits, QjlKind::Gaussian),
                        },
                        r => BlockCodec { repr: r, tq: None },
                    }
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
                        Repr::Tq(_) | Repr::TqG(_) | Repr::TqM(_) => {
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
                (Encoded::Tq(code), Repr::Tq(_) | Repr::TqG(_) | Repr::TqM(_)) => codecs[b]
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
        // Exact tops parallel over queries (not latency-bearing).
        let exact_tops: Vec<Vec<usize>> = {
            let nthreads = 6usize;
            let chunks: Vec<&[usize]> = eval_queries
                .chunks(eval_queries.len().div_ceil(nthreads))
                .collect();
            let parts: Vec<Vec<Vec<usize>>> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunks
                    .iter()
                    .map(|chunk| {
                        let exact_top10 = &exact_top10;
                        let queries_ref = &queries;
                        scope.spawn(move || {
                            chunk
                                .iter()
                                .map(|&qi| exact_top10(&queries_ref[qi * dims..(qi + 1) * dims]))
                                .collect::<Vec<Vec<usize>>>()
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            parts.into_iter().flatten().collect()
        };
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
                           seedbase: u64,
                           exact_tops: &[Vec<usize>]|
         -> (f64, usize) {
            let reprs = reprs_for(preset);
            let codecs = build_codecs(&reprs, seedbase);
            let encoded: Vec<Vec<Encoded>> = (0..rows)
                .map(|i| encode_row(&codecs, block_of(i)))
                .collect();
            let bytes_per_doc: usize = blocks
                .iter()
                .enumerate()
                .map(|(b, (_, len))| match reprs[b] {
                    Repr::Fp16 => len * 2,
                    Repr::Fp8 => len + 8,
                    // Prod charges norm+gamma (8 B); MSE charges norm only (4 B).
                    Repr::Tq(_) | Repr::TqG(_) => codecs[b].tq.as_ref().unwrap().packed_len() + 8,
                    Repr::TqM(_) => codecs[b].tq.as_ref().unwrap().packed_len() + 4,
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
            let mut total_hit1 = 0.0f64;
            let mut total_mrr = 0.0f64;
            let mut total_relrec = 0.0f64;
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
                if exact_tops[qpos].first().is_some_and(|f| est.contains(f)) {
                    total_hit1 += 1.0;
                }
                {
                    let gains = &qrels[&qi];
                    let gain_of = |d: usize| {
                        gains
                            .iter()
                            .find(|(doc, _)| *doc == d)
                            .map(|(_, g)| *g)
                            .unwrap_or(0.0)
                    };
                    if let Some(rank) = est.iter().position(|d| gain_of(*d) > 0.0) {
                        total_mrr += 1.0 / (rank + 1) as f64;
                    }
                    let rel_docs: std::collections::HashSet<usize> =
                        gains.iter().map(|(d, _)| *d).collect();
                    let hits = est.iter().filter(|d| rel_docs.contains(d)).count();
                    total_relrec += hits as f64 / rel_docs.len().max(1) as f64;
                }
                lat_ms.push(funnel_t0.elapsed().as_secs_f64() * 1000.0);
            }
            let mean = total_recall / eval_queries.len() as f64;
            let mean_ndcg = total_ndcg / eval_queries.len() as f64;
            for s in survival.iter_mut() {
                *s /= eval_queries.len() as f64;
            }
            lat_ms.sort_by(|a, b| a.total_cmp(b));
            let pct = |p: f64| lat_ms[((p * lat_ms.len() as f64) as usize).min(lat_ms.len() - 1)];
            let p50_ms = pct(0.50);
            let p95_ms = pct(0.95);
            let p99_ms = pct(0.99);
            let mean_ms = lat_ms.iter().sum::<f64>() / lat_ms.len() as f64;
            let nq = eval_queries.len() as f64;
            let mean_hit1 = total_hit1 / nq;
            let mean_mrr = total_mrr / nq;
            let mean_relrec = total_relrec / nq;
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
                 1@10 = {mean_hit1:.4} mrr@10 = {mean_mrr:.4} relrecall@10 = {mean_relrec:.4} \
                 survival/stage = [{}] funnel p50 = {p50_ms:.1} ms p95 = {p95_ms:.1} ms p99 = {p99_ms:.1} ms mean = {mean_ms:.1} ms \
                 over {} queries, {bytes_per_doc} B/doc, RSS = {rss_mb:.0} MiB",
                survival_str.join(", "),
                eval_queries.len()
            );
            (mean, bytes_per_doc)
        };

        // Preset matrix (dims-adapted): continuity presets from the
        // first MIRACL run, MSE twins at matched budgets, the 416 B
        // TQ3-tail variant, paper-Gaussian Prod, a second seed base,
        // a tighter-cuts variant, and the uniform control.
        // Tq = Prod(orthogonal, legacy), TqG = Prod(Gaussian, paper),
        // TqM = MSE. Shortlists are stage cuts [after b0, after b1].
        let cuts = &[2000usize, 200];
        eval_preset(
            "fp16/fp8/tq4/tq2-prodorth (owner example)",
            &[Repr::Fp16, Repr::Fp8, Repr::Tq(4), Repr::Tq(2)],
            cuts,
            1000,
            &exact_tops,
        );
        eval_preset(
            "Quality664 fp16/fp8/tq4/tq4-prodorth",
            &[Repr::Fp16, Repr::Fp8, Repr::Tq(4), Repr::Tq(4)],
            cuts,
            1000,
            &exact_tops,
        );
        eval_preset(
            "Quality fp16/fp8/tq4mse/tq4mse",
            &[Repr::Fp16, Repr::Fp8, Repr::TqM(4), Repr::TqM(4)],
            cuts,
            1000,
            &exact_tops,
        );
        eval_preset(
            "Balanced384 fp8/tq4/tq3/tq2-prodorth",
            &[Repr::Fp8, Repr::Tq(4), Repr::Tq(3), Repr::Tq(2)],
            cuts,
            1000,
            &exact_tops,
        );
        eval_preset(
            "Balanced fp8/tq4mse/tq3mse/tq2mse",
            &[Repr::Fp8, Repr::TqM(4), Repr::TqM(3), Repr::TqM(2)],
            cuts,
            1000,
            &exact_tops,
        );
        eval_preset(
            "Balanced384 fp8/tq4G/tq3G/tq2G-prodgauss",
            &[Repr::Fp8, Repr::TqG(4), Repr::TqG(3), Repr::TqG(2)],
            cuts,
            1000,
            &exact_tops,
        );
        eval_preset(
            "Compact304 tq4/tq3/tq3/tq2-prodorth",
            &[Repr::Tq(4), Repr::Tq(3), Repr::Tq(3), Repr::Tq(2)],
            cuts,
            1000,
            &exact_tops,
        );
        eval_preset(
            "Compact tq4mse/tq3mse/tq3mse/tq2mse",
            &[Repr::TqM(4), Repr::TqM(3), Repr::TqM(3), Repr::TqM(2)],
            cuts,
            1000,
            &exact_tops,
        );
        eval_preset(
            "TQ3tail416 fp8/tq4/tq3/tq3-prodorth",
            &[Repr::Fp8, Repr::Tq(4), Repr::Tq(3), Repr::Tq(3)],
            cuts,
            1000,
            &exact_tops,
        );
        eval_preset(
            "TQ3tail fp8/tq4mse/tq3mse/tq3mse",
            &[Repr::Fp8, Repr::TqM(4), Repr::TqM(3), Repr::TqM(3)],
            cuts,
            1000,
            &exact_tops,
        );
        eval_preset(
            "Balanced384 prodorth seed2000",
            &[Repr::Fp8, Repr::Tq(4), Repr::Tq(3), Repr::Tq(2)],
            cuts,
            2000,
            &exact_tops,
        );
        eval_preset(
            "Balanced mse seed2000",
            &[Repr::Fp8, Repr::TqM(4), Repr::TqM(3), Repr::TqM(2)],
            cuts,
            2000,
            &exact_tops,
        );
        eval_preset(
            "Balanced384 prodorth cuts500/50",
            &[Repr::Fp8, Repr::Tq(4), Repr::Tq(3), Repr::Tq(2)],
            &[500, 50],
            1000,
            &exact_tops,
        );
        eval_preset(
            "uniform tq3-prodorth",
            &[Repr::Tq(3), Repr::Tq(3), Repr::Tq(3), Repr::Tq(3)],
            cuts,
            1000,
            &exact_tops,
        );
        let _ = rows;
    }
    /// Fast packed-ADC funnel scan (section 4 prototype): block-major
    /// arrays, allocation-free per-doc scoring, bounded top-K via
    /// select_nth. Measures single-thread scan latency percentiles
    /// and ranking parity vs the harness PBQ numbers (the <=0.002
    /// NDCG stretch gate). Presets: Balanced-mse (372 B) and
    /// TQ3tail-mse (404 B): FP8 head + MSE TQ blocks, Hadamard.
    /// Run:
    ///   PBQ_FAST_DIR=<dump> cargo test --release -p turso_core --lib pbq_fast_scan_eval -- --ignored --nocapture
    #[test]
    #[ignore = "needs external corpus dump via PBQ_FAST_DIR"]
    fn pbq_fast_scan_eval() {
        let dir = std::env::var_os("PBQ_FAST_DIR").expect("PBQ_FAST_DIR must be set");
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
        assert_eq!(dims, 768);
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
        let blocks: [(usize, usize); 4] = [(0, 128), (128, 128), (256, 256), (512, 256)];

        // Exact tops (parallel over queries, not latency-bearing).
        let exact_tops: Vec<Vec<usize>> = {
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
            let nthreads = 6usize;
            let chunks: Vec<&[usize]> = eval_queries
                .chunks(eval_queries.len().div_ceil(nthreads))
                .collect();
            let parts: Vec<Vec<Vec<usize>>> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunks
                    .iter()
                    .map(|chunk| {
                        let exact_top10 = &exact_top10;
                        let queries_ref = &queries;
                        scope.spawn(move || {
                            chunk
                                .iter()
                                .map(|&qi| exact_top10(&queries_ref[qi * dims..(qi + 1) * dims]))
                                .collect::<Vec<Vec<usize>>>()
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            parts.into_iter().flatten().collect()
        };
        let ndcg_of = |ranked: &[usize], qi: usize| -> f64 {
            let gains = &qrels[&qi];
            let dcg: f64 = ranked
                .iter()
                .take(10)
                .enumerate()
                .map(|(r, &d)| {
                    let g = gains
                        .iter()
                        .find(|(doc, _)| *doc == d)
                        .map(|(_, g)| *g)
                        .unwrap_or(0.0);
                    g / ((r + 2) as f64).log2()
                })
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

        // Block-major build for one tail-bits preset.
        struct FastCorpus {
            // block 0: FP8 minmax
            fp8_q: Vec<u8>,       // rows * 128
            fp8_alpha: Vec<f32>,  // rows
            fp8_shift: Vec<f32>,  // rows
            fp8_normsq: Vec<f32>, // rows, dequantized block norm^2
            // blocks 1..4: MSE TQ packed codes (Hadamard)
            codecs: Vec<TurboQuantCodec>, // 3 codecs (blocks 1,2,3)
            packed: Vec<Vec<u8>>,         // per block: rows * packed_block_len
            packed_len: Vec<usize>,       // per block
            norms: Vec<Vec<f32>>,         // per block: rows (segment norms)
        }
        let build = |tail_bits: [u8; 3]| -> FastCorpus {
            let t0 = std::time::Instant::now();
            let mut fp8_q = vec![0u8; rows * 128];
            let mut fp8_alpha = vec![0.0f32; rows];
            let mut fp8_shift = vec![0.0f32; rows];
            let mut fp8_normsq = vec![0.0f32; rows];
            let mut codecs = Vec::new();
            let mut packed: Vec<Vec<u8>> = Vec::new();
            let mut packed_len: Vec<usize> = Vec::new();
            let mut norms: Vec<Vec<f32>> = Vec::new();
            for (bi, &bits) in tail_bits.iter().enumerate() {
                let blen = blocks[bi + 1].1;
                let codec = TurboQuantCodec::new(
                    blen,
                    TurboQuantConfig {
                        bits,
                        mode: TurboQuantMode::Mse,
                        seed: 1000 + (bi + 1) as u64,
                        rotation: RotationKind::Hadamard,
                        qjl: QjlKind::Gaussian,
                    },
                )
                .unwrap();
                packed_len.push(codec.packed_len());
                packed.push(vec![0u8; rows * codec.packed_len()]);
                codecs.push(codec);
                norms.push(vec![0.0f32; rows]);
            }
            for i in 0..rows {
                let row = &corpus[i * dims..(i + 1) * dims];
                // FP8 head
                let seg = &row[0..128];
                let (mut mn, mut mx) = (f32::INFINITY, f32::NEG_INFINITY);
                for &v in seg {
                    mn = mn.min(v);
                    mx = mx.max(v);
                }
                let alpha = if mx > mn { (mx - mn) / 255.0 } else { 0.0 };
                let mut nsq = 0.0f32;
                for (j, &v) in seg.iter().enumerate() {
                    let qv = if alpha == 0.0 {
                        0u8
                    } else {
                        (((v - mn) / alpha + 0.5) as i32).clamp(0, 255) as u8
                    };
                    fp8_q[i * 128 + j] = qv;
                    let dv = alpha * qv as f32 + mn;
                    nsq += dv * dv;
                }
                fp8_alpha[i] = alpha;
                fp8_shift[i] = mn;
                fp8_normsq[i] = nsq;
                // TQ blocks
                for (bi, codec) in codecs.iter().enumerate() {
                    let (start, blen) = blocks[bi + 1];
                    let code = codec.encode(&row[start..start + blen]).unwrap();
                    let pl = packed_len[bi];
                    packed[bi][i * pl..(i + 1) * pl].copy_from_slice(&code.mse_packed);
                    norms[bi][i] = code.norm;
                }
            }
            eprintln!(
                "FAST build tail={tail_bits:?} in {:.1}s",
                t0.elapsed().as_secs_f64()
            );
            FastCorpus {
                fp8_q,
                fp8_alpha,
                fp8_shift,
                fp8_normsq,
                codecs,
                packed,
                packed_len,
                norms,
            }
        };

        let run_preset = |label: &str,
                          tail_bits: [u8; 3],
                          anchor_recall: f64,
                          anchor_ndcg: f64,
                          stage0_mode: u8| {
            let dmode = dot_mode();
            eprintln!("FAST {label}: dot mode = {dmode:?}");
            let fc = build(tail_bits);
            // Kernel oracle check: dispatched dot == scalar dot.
            {
                let q0 = &queries[eval_queries[0] * dims..(eval_queries[0] + 1) * dims];
                for i in (0..rows).step_by(4096) {
                    let bytes = &fc.fp8_q[i * 128..(i + 1) * 128];
                    let a = fp8_dot_scalar(bytes, &q0[0..128]);
                    let b = fp8_dot(bytes, &q0[0..128], dmode);
                    assert!(
                        (a - b).abs() < 1e-3 * a.abs().max(1.0),
                        "fp8_dot {dmode:?} mismatch at row {i}: {a} vs {b}"
                    );
                }
            }
            // Per-query ADC tables: table[bi][coord * levels + level]
            //   = codebook[level] * rotated_q[coord]
            let mut lat_ms: Vec<f64> = Vec::with_capacity(eval_queries.len());
            let mut recall_sum = 0.0f64;
            let mut ndcg_sum = 0.0f64;
            let mut scored: Vec<(f32, f32, u32)> = Vec::with_capacity(rows); // score, raw, idx
            let mut cand: Vec<(f32, f32, u32)> = Vec::with_capacity(2000); // raw, prefix_normsq, idx
            let mut best: Vec<(f32, f32, u32)> = Vec::with_capacity(2048);
            let mut blk: Vec<(f32, f32, u32)> = Vec::with_capacity(8192);
            let (mut t_prep, mut t_dot, mut t_sel, mut t_stages) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
            for (qpos, &qi) in eval_queries.iter().enumerate() {
                let t0 = std::time::Instant::now();
                let q = &queries[qi * dims..(qi + 1) * dims];
                // Prepare per-block rotated queries + ADC tables.
                let mut tables: Vec<Vec<f32>> = Vec::with_capacity(3);
                let mut stage_bits: Vec<u8> = Vec::with_capacity(3);
                for (bi, codec) in fc.codecs.iter().enumerate() {
                    let (start, blen) = blocks[bi + 1];
                    let prepared = codec.prepare_query(&q[start..start + blen]).unwrap();
                    let levels = 1usize << tail_bits[bi];
                    let mut table = vec![0.0f32; blen * levels];
                    for c in 0..blen {
                        let rv = prepared.rotated[c];
                        for l in 0..levels {
                            table[c * levels + l] = (codec.codebook[l] as f32) * rv;
                        }
                    }
                    tables.push(table);
                    stage_bits.push(tail_bits[bi]);
                }
                let t_after_prep = std::time::Instant::now();
                t_prep += t_after_prep.duration_since(t0).as_secs_f64();
                let qseg0 = &q[0..128];
                let qsum0: f32 = qseg0.iter().sum();
                let (qq, sq) = if stage0_mode == 2 {
                    prepare_int_query(qseg0)
                } else {
                    (
                        turso_vector_simd::QuantizedQuery8::try_from_i8([0i8; 128]).unwrap(),
                        1.0,
                    )
                };
                // Stage 0: FP8 scan, prefix-cosine ranking score.
                // mode 0: float dot + whole-corpus select (materializes
                //   score array); mode 1: float dot + blocked top-K
                //   (memory O(block + 2000)); mode 2: int dot + blocked.
                let score_of = |i: usize, fc: &FastCorpus| -> (f32, f32) {
                    let bytes = &fc.fp8_q[i * 128..(i + 1) * 128];
                    let raw = if stage0_mode == 2 {
                        let barr: &[u8; 128] = bytes.try_into().expect("128 head coords");
                        fc.fp8_alpha[i] * (fp8_dot_int_prepared(barr, &qq) as f64 * sq) as f32
                            + fc.fp8_shift[i] * qsum0
                    } else {
                        fc.fp8_alpha[i] * fp8_dot(bytes, qseg0, dmode) + fc.fp8_shift[i] * qsum0
                    };
                    let dn = fc.fp8_normsq[i].sqrt();
                    (if dn > 0.0 { raw / dn } else { 0.0 }, raw)
                };
                let cmp_desc = |a: &(f32, f32, u32), b: &(f32, f32, u32)| {
                    b.0.total_cmp(&a.0).then_with(|| a.2.cmp(&b.2))
                };
                if stage0_mode == 0 {
                    scored.clear();
                    for i in 0..rows {
                        let (s, r) = score_of(i, &fc);
                        scored.push((s, r, i as u32));
                    }
                    let t_after_dot = std::time::Instant::now();
                    t_dot += t_after_dot.duration_since(t_after_prep).as_secs_f64();
                    if scored.len() > 2000 {
                        scored.select_nth_unstable_by(2000, cmp_desc);
                        scored.truncate(2000);
                    }
                    scored.sort_by(cmp_desc);
                    cand.clear();
                    for &(_score, raw, idx) in &scored {
                        cand.push((raw, fc.fp8_normsq[idx as usize], idx));
                    }
                    let t_after_sel = std::time::Instant::now();
                    t_sel += t_after_sel.duration_since(t_after_dot).as_secs_f64();
                } else {
                    best.clear();
                    for start in (0..rows).step_by(8192) {
                        blk.clear();
                        let end = (start + 8192).min(rows);
                        for i in start..end {
                            let (s, r) = score_of(i, &fc);
                            blk.push((s, r, i as u32));
                        }
                        if blk.len() > 2000 {
                            blk.select_nth_unstable_by(2000, cmp_desc);
                            blk.truncate(2000);
                        }
                        best.append(&mut blk);
                        if best.len() > 2000 {
                            best.select_nth_unstable_by(2000, cmp_desc);
                            best.truncate(2000);
                        }
                    }
                    best.sort_by(cmp_desc);
                    cand.clear();
                    for &(_score, raw, idx) in &best {
                        cand.push((raw, fc.fp8_normsq[idx as usize], idx));
                    }
                    // Blocked mode interleaves scoring/selection; report
                    // the whole stage-0 as dot time (sel folded in).
                    let t_after_dot = std::time::Instant::now();
                    t_dot += t_after_dot.duration_since(t_after_prep).as_secs_f64();
                }
                let t_after_sel = std::time::Instant::now();
                // Stages 1..3 with packed ADC.
                for bi in 0..3 {
                    let codec = &fc.codecs[bi];
                    let bits = stage_bits[bi];
                    let levels = 1usize << bits;
                    let table = &tables[bi];
                    let pl = fc.packed_len[bi];
                    let packed_b = &fc.packed[bi];
                    let blen = blocks[bi + 1].1;
                    let nscale_base = 1.0f32 / (codec.padded_dims as f32).sqrt();
                    let cut = if bi == 2 { 10usize } else { 200 };
                    struct C {
                        raw: f32,
                        nsq: f32,
                        idx: u32,
                    }
                    let mut next: Vec<C> = Vec::with_capacity(cand.len());
                    for &(raw_prev, nsq_prev, idx) in &cand {
                        let i = idx as usize;
                        let pbytes = &packed_b[i * pl..(i + 1) * pl];
                        let mut acc = 0.0f32;
                        let mut bitpos = 0usize;
                        for c in 0..blen {
                            let code_idx = extract(pbytes, bitpos, bits);
                            bitpos += bits as usize;
                            acc += table[c * levels + code_idx];
                        }
                        let contrib = acc * fc.norms[bi][i] * nscale_base;
                        next.push(C {
                            raw: raw_prev + contrib,
                            nsq: nsq_prev
                                + (fc.norms[bi][i] as f64 * fc.norms[bi][i] as f64) as f32,
                            idx,
                        });
                    }
                    next.sort_by(|a, b| {
                        let sa = if a.nsq > 0.0 {
                            a.raw / a.nsq.sqrt()
                        } else {
                            0.0
                        };
                        let sb = if b.nsq > 0.0 {
                            b.raw / b.nsq.sqrt()
                        } else {
                            0.0
                        };
                        sb.total_cmp(&sa).then_with(|| a.idx.cmp(&b.idx))
                    });
                    next.truncate(cut);
                    cand.clear();
                    cand.extend(next.into_iter().map(|c| (c.raw, c.nsq, c.idx)));
                }
                t_stages += t_after_sel.elapsed().as_secs_f64();
                let est: Vec<usize> = cand.iter().map(|c| c.2 as usize).collect();
                let exact = &exact_tops[qpos];
                recall_sum +=
                    est.iter().filter(|i| exact.contains(i)).count() as f64 / exact.len() as f64;
                ndcg_sum += ndcg_of(&est, qi);
                lat_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            lat_ms.sort_by(|a, b| a.total_cmp(b));
            let pct = |p: f64| lat_ms[((p * lat_ms.len() as f64) as usize).min(lat_ms.len() - 1)];
            let n = eval_queries.len() as f64;
            let recall = recall_sum / n;
            let ndcg = ndcg_sum / n;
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
            eprintln!(
                "FAST {label}: recall@10 = {recall:.4} (harness {anchor_recall:.4}, d={:.4}) ndcg@10 = {ndcg:.4} (harness {anchor_ndcg:.4}, d={:.4}) \
                 scan p50 = {:.1} ms p95 = {:.1} ms p99 = {:.1} ms mean = {:.1} ms RSS = {rss_mb:.0} MiB \
                 [prep {:.2} dot {:.2} select {:.2} stages {:.2} ms/query]",
                recall - anchor_recall,
                ndcg - anchor_ndcg,
                pct(0.50),
                pct(0.95),
                pct(0.99),
                lat_ms.iter().sum::<f64>() / lat_ms.len() as f64,
                t_prep * 1000.0 / n,
                t_dot * 1000.0 / n,
                t_sel * 1000.0 / n,
                t_stages * 1000.0 / n
            );
            assert!(
                ndcg >= anchor_ndcg - 0.002,
                "{label}: NDCG {ndcg} regressed >0.002 vs harness {anchor_ndcg}"
            );
            assert!(
                recall >= anchor_recall - 0.002,
                "{label}: recall {recall} regressed >0.002 vs harness {anchor_recall}"
            );
        };

        // Harness anchors (extended PBQ run): RU Balanced-mse
        // 0.9196/0.8421, TQ3tail-mse 0.9343/0.8455; EN 0.8986/0.7317,
        // 0.9168/0.7375. Locality note: f32 ADC vs harness f64 scores.
        let is_ru = eval_queries.len() > 1000;
        let (bal_r, bal_n, tail_r, tail_n) = if is_ru {
            (0.9196, 0.8421, 0.9343, 0.8455)
        } else {
            (0.8986, 0.7317, 0.9168, 0.7375)
        };
        // Labels charge the stored fp8 block normsq (+4 B/doc):
        // persistent sizes are 376 B / 408 B, not 372/404.
        run_preset("Balanced-mse376-float-select", [4, 3, 2], bal_r, bal_n, 0);
        run_preset("Balanced-mse376-float-blocked", [4, 3, 2], bal_r, bal_n, 1);
        run_preset("Balanced-mse376-intdot-blocked", [4, 3, 2], bal_r, bal_n, 2);
        run_preset("TQ3tail-mse408-float-select", [4, 3, 3], tail_r, tail_n, 0);
        run_preset(
            "TQ3tail-mse408-intdot-blocked",
            [4, 3, 3],
            tail_r,
            tail_n,
            2,
        );

        // Uniform TQ-MSE4 (Haar, seed 7) ADC scan latency on a
        // 64-query sample, single thread: the PBQ justification
        // check (uniform recall is higher: 0.9387 RU / 0.9259 EN
        // at 388 B from the retrieval matrix; PBQ must win on
        // scan time / bytes read).
        {
            let t0 = std::time::Instant::now();
            let codec = TurboQuantCodec::new(
                dims,
                config_qjl(
                    4,
                    TurboQuantMode::Mse,
                    RotationKind::Dense,
                    QjlKind::Gaussian,
                    7,
                ),
            )
            .unwrap();
            let nthreads = 6usize;
            let step = rows.div_ceil(nthreads);
            let codes_parts: Vec<Vec<TurboQuantCode>> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..rows)
                    .step_by(step)
                    .map(|start| {
                        let end = (start + step).min(rows);
                        let codec = &codec;
                        let corpus_ref = &corpus;
                        scope.spawn(move || {
                            (start..end)
                                .map(|i| {
                                    codec.encode(&corpus_ref[i * dims..(i + 1) * dims]).unwrap()
                                })
                                .collect::<Vec<TurboQuantCode>>()
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let codes: Vec<TurboQuantCode> = codes_parts.into_iter().flatten().collect();
            assert_eq!(codes.len(), rows);
            eprintln!(
                "UNIF mse4-haar encode (6thr) in {:.1}s, {} B/doc",
                t0.elapsed().as_secs_f64(),
                codec.packed_len() + 4
            );
            let nsq_scale = 1.0f32 / (dims as f32).sqrt();
            let mut lat: Vec<f64> = Vec::new();
            let mut rec_sum = 0.0f64;
            let sample_n = 64usize.min(eval_queries.len());
            let mut buf: Vec<(f32, u32)> = Vec::with_capacity(rows);
            for pos in 0..sample_n {
                let qi = eval_queries[pos];
                let q = &queries[qi * dims..(qi + 1) * dims];
                let tq0 = std::time::Instant::now();
                let prepared = codec.prepare_query(q).unwrap();
                // ADC table: 768 coords x 16 levels.
                let mut table = vec![0.0f32; dims * 16];
                for c in 0..dims {
                    let rv = prepared.rotated[c];
                    for (l, cb) in codec.codebook.iter().enumerate() {
                        table[c * 16 + l] = (*cb as f32) * rv;
                    }
                }
                buf.clear();
                for (i, code) in codes.iter().enumerate() {
                    // codebook index range guaranteed by validate in
                    // estimate path; here packed bits are self-produced.
                    let mut acc = 0.0f32;
                    let mut bitpos = 0usize;
                    let packed = &code.mse_packed;
                    for c in 0..dims {
                        let idx = extract(packed, bitpos, 4);
                        bitpos += 4;
                        acc += table[c * 16 + idx];
                    }
                    let score = acc * code.norm * nsq_scale;
                    buf.push((score, i as u32));
                }
                buf.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                let est: Vec<usize> = buf.iter().take(10).map(|x| x.1 as usize).collect();
                let exact = &exact_tops[pos];
                rec_sum +=
                    est.iter().filter(|i| exact.contains(i)).count() as f64 / exact.len() as f64;
                lat.push(tq0.elapsed().as_secs_f64() * 1000.0);
            }
            lat.sort_by(|a, b| a.total_cmp(b));
            let p50 = lat[lat.len() / 2];
            eprintln!(
                "UNIF mse4-haar scan (1thr, {sample_n}q sample): p50 = {p50:.1} ms mean = {:.1} ms sample recall@10 = {:.4} (full-corpus matrix: RU 0.9387 / EN 0.9259)",
                lat.iter().sum::<f64>() / lat.len() as f64,
                rec_sum / sample_n as f64
            );
        }
    }

    // ---- SIMD conformance residuals (slice 2) ----

    fn oracle_dot_f64(a: &[f32], b: &[f32]) -> f64 {
        a.iter()
            .zip(b.iter())
            .map(|(x, y)| *x as f64 * *y as f64)
            .sum()
    }

    fn nan_aware_eq(a: f64, b: f64) -> bool {
        a == b || (a.is_nan() && b.is_nan())
    }

    fn tol_for(expect: f64, sum_abs: f64) -> f64 {
        1e-4 * sum_abs.max(expect.abs()).max(1.0)
    }

    #[cfg(feature = "simd")]
    #[test]
    fn simsimd_kernels_match_oracle() {
        use simsimd::SpatialSimilarity;
        let mut state = 0xC0FF_EE00_1234u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            ((state >> 40) as f64 / (1u64 << 23) as f64 - 1.0) as f32
        };
        // Backing stores for misaligned slices.
        let mut raw_a = vec![0.0f32; 1024];
        let mut raw_b = vec![0.0f32; 1024];
        for x in raw_a.iter_mut() {
            *x = next();
        }
        for x in raw_b.iter_mut() {
            *x = next();
        }
        // Extrema baked into the heads of the backing stores.
        // 1e15 (not 1e30): f32 l2 squares intermediates, and
        // (1e30)^2 overflows f32 to inf in the kernel while the
        // f64 oracle stays finite — that overflow is inherent
        // f32 kernel semantics, documented here by avoiding it.
        for i in 0..8 {
            raw_a[i] = if i % 2 == 0 { 1e15 } else { -1e15 };
            raw_b[i] = 1.0;
        }
        for len in [
            1usize, 2, 3, 4, 7, 8, 15, 16, 17, 31, 32, 63, 64, 100, 127, 128, 129, 255, 256, 300,
            768,
        ] {
            for off in [0usize, 1, 3] {
                let a = &raw_a[off..off + len];
                let b = &raw_b[off..off + len];
                let sum_abs: f64 = a
                    .iter()
                    .zip(b.iter())
                    .map(|(x, y)| (*x as f64 * *y as f64).abs())
                    .sum();
                let expect_dot = oracle_dot_f64(a, b);
                let got_dot = <f32 as SpatialSimilarity>::dot(a, b).unwrap_or(f64::NAN);
                assert!(
                    nan_aware_eq(got_dot, expect_dot)
                        || (got_dot - expect_dot).abs() <= tol_for(expect_dot, sum_abs),
                    "simsimd f32 dot len={len} off={off} got={got_dot} expect={expect_dot}"
                );
                let expect_l2: f64 = a
                    .iter()
                    .zip(b.iter())
                    .map(|(x, y)| {
                        let d = *x as f64 - *y as f64;
                        d * d
                    })
                    .sum::<f64>()
                    .sqrt();
                let got_l2 = <f32 as SpatialSimilarity>::euclidean(a, b).unwrap_or(f64::NAN);
                assert!(
                    nan_aware_eq(got_l2, expect_l2)
                        || (got_l2 - expect_l2).abs() <= 1e-4 * expect_l2.max(1.0),
                    "simsimd f32 l2 len={len} off={off} got={got_l2} expect={expect_l2}"
                );
                let na: f64 = a
                    .iter()
                    .map(|x| (*x as f64) * (*x as f64))
                    .sum::<f64>()
                    .sqrt();
                let nb: f64 = b
                    .iter()
                    .map(|x| (*x as f64) * (*x as f64))
                    .sum::<f64>()
                    .sqrt();
                // simsimd cosine returns *distance* (1 - similarity):
                // both-zero -> 0, one-zero -> 1 (production fallback matches).
                let expect_cos = if na == 0.0 && nb == 0.0 {
                    0.0
                } else if na == 0.0 || nb == 0.0 {
                    1.0
                } else {
                    1.0 - expect_dot / (na * nb)
                };
                let got_cos = <f32 as SpatialSimilarity>::cosine(a, b).unwrap_or(f64::NAN);
                assert!(
                    nan_aware_eq(got_cos, expect_cos)
                        || (got_cos - expect_cos).abs() <= 1e-4 * expect_cos.abs().max(1.0),
                    "simsimd f32 cos len={len} off={off} got={got_cos} expect={expect_cos}"
                );
                // f64 tier.
                let a64: Vec<f64> = a.iter().map(|x| *x as f64).collect();
                let b64: Vec<f64> = b.iter().map(|x| *x as f64).collect();
                let got64 = <f64 as SpatialSimilarity>::dot(&a64, &b64).unwrap_or(f64::NAN);
                assert!(
                    nan_aware_eq(got64, expect_dot)
                        || (got64 - expect_dot).abs() <= tol_for(expect_dot, sum_abs),
                    "simsimd f64 dot len={len} off={off} got={got64} expect={expect_dot}"
                );
            }
        }
        // Nonfinite policy: NaN propagates; Inf*0 = NaN; cosine(0-vector)=NaN.
        let with_nan = [1.0f32, f32::NAN, 2.0];
        let ones = [1.0f32, 1.0, 1.0];
        assert!(<f32 as SpatialSimilarity>::dot(&with_nan, &ones)
            .unwrap_or(f64::NAN)
            .is_nan());
        let with_inf = [f32::INFINITY, 1.0];
        let zeros2 = [0.0f32, 1.0];
        assert!(<f32 as SpatialSimilarity>::dot(&with_inf, &zeros2)
            .unwrap_or(f64::NAN)
            .is_nan());
        let zero3 = [0.0f32, 0.0, 0.0];
        // simsimd convention: zero vector is maximally distant
        // (cosine distance 1.0), two zero vectors identical (0.0).
        assert_eq!(
            <f32 as SpatialSimilarity>::cosine(&zero3, &ones).unwrap_or(f64::NAN),
            1.0
        );
        assert_eq!(
            <f32 as SpatialSimilarity>::cosine(&zero3, &zero3).unwrap_or(f64::NAN),
            0.0
        );
    }

    #[cfg(feature = "simd-lib")]
    #[test]
    fn archmage_backend_matches_oracle() {
        use super::simd_lib_backend::{fp8_dot_int_lib, fp8_dot_lib};
        let mut state = 0xABCD_1234u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for len in [0usize, 1, 16, 100, 128, 300, 768] {
            let bytes: Vec<u8> = (0..len).map(|_| (next() & 0xff) as u8).collect();
            let q: Vec<f32> = (0..len)
                .map(|_| ((next() >> 40) as f64 / (1u64 << 23) as f64 - 1.0) as f32)
                .collect();
            let expect: f64 = bytes
                .iter()
                .zip(q.iter())
                .map(|(b, x)| *b as f64 * *x as f64)
                .sum();
            let sum_abs: f64 = bytes
                .iter()
                .zip(q.iter())
                .map(|(b, x)| (*b as f64 * *x as f64).abs())
                .sum();
            let got = fp8_dot_lib(&bytes, &q) as f64;
            assert!(
                (got - expect).abs() <= tol_for(expect, sum_abs),
                "archmage fp8 len={len} got={got} expect={expect}"
            );
        }
        // Integer maddubs path at exactly 128 with |q| <= 63: exact.
        for _ in 0..200 {
            let bytes: Vec<u8> = (0..128).map(|_| (next() & 0xff) as u8).collect();
            let qi: Vec<i8> = (0..128).map(|_| ((next() % 127) as i8) - 63).collect();
            let expect: i64 = bytes
                .iter()
                .zip(qi.iter())
                .map(|(b, x)| *b as i64 * *x as i64)
                .sum();
            assert_eq!(fp8_dot_int_lib(&bytes, &qi) as i64, expect);
        }
        // Out-of-contract shapes fall back to the scalar semantics.
        let bytes = vec![255u8; 128];
        let qi = vec![127i8; 128];
        let expect: i64 = bytes
            .iter()
            .zip(qi.iter())
            .map(|(b, x)| *b as i64 * *x as i64)
            .sum();
        assert_eq!(fp8_dot_int_lib(&bytes, &qi) as i64, expect);
    }

    #[test]
    fn harness_catches_lane_drop_mutation() {
        // Mutation control: a kernel that drops half of each
        // 16-lane group (the historical WASM lane-pairing bug
        // shape) must be caught by the oracle comparison on
        // this input class — proving the harness is sensitive.
        let bytes: Vec<u8> = (0..128).map(|i| (i * 37 % 251) as u8).collect();
        let q: Vec<f32> = (0..128).map(|i| (i as f32) * 0.01 - 0.5).collect();
        let expect: f64 = bytes
            .iter()
            .zip(q.iter())
            .map(|(b, x)| *b as f64 * *x as f64)
            .sum();
        let sum_abs: f64 = bytes
            .iter()
            .zip(q.iter())
            .map(|(b, x)| (*b as f64 * *x as f64).abs())
            .sum();
        let broken: f64 = bytes
            .iter()
            .zip(q.iter())
            .enumerate()
            .filter(|(i, _)| i % 16 < 8)
            .map(|(_, (b, x))| *b as f64 * *x as f64)
            .sum();
        assert!(
            (broken - expect).abs() > tol_for(expect, sum_abs),
            "mutation control ineffective: broken={broken} expect={expect}"
        );
        // And the real kernel agrees with the oracle on the same input.
        let ba: &[u8; 128] = bytes.as_slice().try_into().unwrap();
        let qa: &[f32; 128] = q.as_slice().try_into().unwrap();
        let got = turso_vector_simd::fp8_dot_128(ba, qa) as f64;
        assert!((got - expect).abs() <= tol_for(expect, sum_abs));
    }

    #[cfg(unix)]
    #[test]
    fn guard_page_kernels_do_not_overread() {
        // Place kernel inputs flush against PROT_NONE guard
        // pages (both sides). Any out-of-bounds read by a SIMD
        // kernel segfaults the test binary — a loud failure.
        const PAGE: usize = 4096;
        unsafe {
            let base = libc::mmap(
                std::ptr::null_mut(),
                PAGE * 3,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            assert_ne!(base, libc::MAP_FAILED);
            assert_eq!(libc::mprotect(base, PAGE, libc::PROT_NONE), 0);
            assert_eq!(libc::mprotect(base.add(PAGE * 2), PAGE, libc::PROT_NONE), 0);
            let mid = base.add(PAGE);
            // End-aligned inputs flush against the top guard.
            let bytes_end = mid.add(PAGE - 128) as *mut u8;
            let q_end = mid.add(PAGE - 128 * 4) as *mut f32;
            for i in 0..128 {
                *bytes_end.add(i) = (i * 37 % 251) as u8;
                *q_end.add(i) = i as f32 * 0.01 - 0.5;
            }
            // Start-aligned inputs flush against the bottom guard.
            let bytes_start = mid as *mut u8;
            let q_start = mid.add(512) as *mut f32;
            for i in 0..128 {
                *bytes_start.add(i) = 200;
                *q_start.add(i) = 0.25;
            }
            let b_end: &[u8; 128] = &*(bytes_end as *const [u8; 128]);
            let qe: &[f32; 128] = &*(q_end as *const [f32; 128]);
            let b_start: &[u8; 128] = &*(bytes_start as *const [u8; 128]);
            let qs: &[f32; 128] = &*(q_start as *const [f32; 128]);
            let expect_end: f64 = b_end
                .iter()
                .zip(qe.iter())
                .map(|(b, x)| *b as f64 * *x as f64)
                .sum();
            let got_end = turso_vector_simd::fp8_dot_128(b_end, qe) as f64;
            let sum_abs: f64 = b_end
                .iter()
                .zip(qe.iter())
                .map(|(b, x)| (*b as f64 * *x as f64).abs())
                .sum();
            assert!((got_end - expect_end).abs() <= tol_for(expect_end, sum_abs));
            let _ = turso_vector_simd::fp8_dot(b_end, qe);
            let got_start = turso_vector_simd::fp8_dot_128(b_start, qs) as f64;
            assert!((got_start - 128.0 * 200.0 * 0.25).abs() <= 1e-3 * 6400.0);
            // Integer kernel at both edges (bounded query).
            let qi_arr = [63i8; 128];
            let qq = turso_vector_simd::QuantizedQuery8::try_from_i8(qi_arr).unwrap();
            let _ = turso_vector_simd::u8_i8_dot_128(b_end, &qq);
            let _ = turso_vector_simd::u8_i8_dot_128(b_start, &qq);
            assert_eq!(libc::munmap(base, PAGE * 3), 0);
        }
    }
}
