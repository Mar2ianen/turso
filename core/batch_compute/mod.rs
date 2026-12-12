//! Storage-independent batch compute over typed `f32` columns.
//!
//! Slice 1: kernel-level Scan/Filter/Projection/Distance/Reduce/TopK
//! over contiguous in-memory batches. This is NOT SQL semantics: input
//! must already be decoded `f32` values with affinity, collation, NULL
//! and NaN policy applied by the caller. There is no NULL bitmap yet;
//! callers must restrict batches to non-NULL typed columns. Planner /
//! VDBE integration is a separate slice.
//!
//! Visibility is `pub(crate)` in normal builds (so bindings and the
//! planner cannot accidentally treat this as SQL semantics) and `pub`
//! under the `bench`/`fuzz` features for the external bench crate,
//! mirroring the `vdbe` module pattern in `core/lib.rs`.

pub mod kernels;

use crate::alloc::Vec;
use crate::vector::operations::distance_cos::f32_slice_distance_cos;
use crate::vector::operations::distance_dot::f32_slice_dot;
use crate::vector::operations::distance_l2::f32_slice_distance_l2;
use std::cmp::Ordering;
use std::collections::BinaryHeap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchError {
    /// `data.len()` is not a multiple of `dims`, or `dims == 0` with data.
    InvalidShape,
    /// Query length does not match batch row width.
    QueryDims,
    /// `out` slice length does not match batch row count.
    OutputLength,
}

impl std::fmt::Display for BatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidShape => write!(f, "batch data length is not a multiple of dims"),
            Self::QueryDims => write!(f, "query length does not match batch dims"),
            Self::OutputLength => write!(f, "output length does not match batch rows"),
        }
    }
}

impl std::error::Error for BatchError {}

/// A contiguous row-major f32 batch: `rows()` rows of `dims` values.
/// Fields are public for bench ergonomics; the shape invariant
/// (`data.len() % dims == 0`) is only enforced by [F32Batch::new] —
/// literal construction can break it, and `row()` then panics.
#[derive(Clone, Copy, Debug)]
pub struct F32Batch<'a> {
    pub data: &'a [f32],
    pub dims: usize,
}

impl<'a> F32Batch<'a> {
    pub fn new(data: &'a [f32], dims: usize) -> Result<Self, BatchError> {
        if dims == 0 && !data.is_empty() {
            return Err(BatchError::InvalidShape);
        }
        if dims != 0 && data.len() % dims != 0 {
            return Err(BatchError::InvalidShape);
        }
        Ok(Self { data, dims })
    }

    pub fn rows(&self) -> usize {
        if self.dims == 0 {
            0
        } else {
            self.data.len() / self.dims
        }
    }

    /// Row `i`. Panics if `i >= rows()` (documented precondition;
    /// indices from [filter_rows_gt] are in range by construction).
    pub fn row(&self, i: usize) -> &'a [f32] {
        &self.data[i * self.dims..(i + 1) * self.dims]
    }
}

/// Flat selection indices where `data[i] > threshold` (NaN compares
/// false). Returns offsets into the flat slice, NOT row indices; use
/// [filter_rows_gt] for row selection over a batch.
pub fn filter_values_gt(data: &[f32], threshold: f32) -> Vec<u32> {
    kernels::filter_gt_scalar(data, threshold)
}

/// Row indices whose column `col` value exceeds `threshold`.
pub fn filter_rows_gt(batch: F32Batch<'_>, col: usize, threshold: f32) -> Vec<u32> {
    let mut out = Vec::new();
    for i in 0..batch.rows() {
        if batch.row(i)[col] > threshold {
            out.push(i as u32);
        }
    }
    out
}

/// Gather rows by selection indices into a new flat buffer.
/// Panics on any out-of-range index (precondition: indices come from
/// [filter_rows_gt] or equivalent in-range sources).
pub fn project_rows(batch: F32Batch<'_>, indices: &[u32]) -> Vec<f32> {
    let mut out = Vec::with_capacity(indices.len() * batch.dims);
    for &index in indices {
        out.extend_from_slice(batch.row(index as usize));
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DistanceKind {
    Cosine,
    L2,
    Dot,
}

/// Compute per-row distances from `query` into `out` (raw dot product
/// for `Dot`, positive sign; cosine/L2 follow the existing vector
/// kernel conventions including zero-vector handling). Results narrow
/// f64 kernel outputs to f32 (extreme finite f64 dots become inf).
pub fn distance_batch(
    query: &[f32],
    batch: F32Batch<'_>,
    kind: DistanceKind,
    out: &mut [f32],
) -> Result<(), BatchError> {
    if query.len() != batch.dims {
        return Err(BatchError::QueryDims);
    }
    if out.len() != batch.rows() {
        return Err(BatchError::OutputLength);
    }
    for (i, slot) in out.iter_mut().enumerate() {
        let row = batch.row(i);
        let d = match kind {
            DistanceKind::Cosine => f32_slice_distance_cos(query, row),
            DistanceKind::L2 => f32_slice_distance_l2(query, row),
            DistanceKind::Dot => f32_slice_dot(query, row),
        };
        *slot = d as f32;
    }
    Ok(())
}

/// Naive f32 reduction (NOT SQL SUM: no KBN compensation, NULL or
/// overflow semantics). Dispatch may reassociate via AVX2 lanes.
pub fn reduce_sum(data: &[f32]) -> f32 {
    kernels::sum(data)
}

pub fn count_gt(data: &[f32], threshold: f32) -> usize {
    kernels::count_gt(data, threshold)
}

struct TopKItem {
    score: f32,
    index: usize,
}

// Heap order: worst retained item at the root (largest score by
// total_cmp — NaN last — then largest index).
impl PartialEq for TopKItem {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for TopKItem {}
impl PartialOrd for TopKItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
fn score_key(score: f32) -> f32 {
    // All NaNs (either sign) order last, ahead of nothing — total_cmp
    // alone would put negative NaN before -inf.
    if score.is_nan() {
        f32::INFINITY
    } else {
        score
    }
}

impl Ord for TopKItem {
    fn cmp(&self, other: &Self) -> Ordering {
        score_key(self.score)
            .total_cmp(&score_key(other.score))
            .then_with(|| self.index.cmp(&other.index))
    }
}

/// Smallest `k` scores with ties broken by ascending index; NaN
/// scores (either sign) key as +inf, i.e. in the last tie group.
/// Returns `(row_index, score)` sorted ascending by (score key, index).
pub fn top_k_smallest(scores: &[f32], k: usize) -> Vec<(usize, f32)> {
    if k == 0 {
        return Vec::new();
    }
    let mut heap: BinaryHeap<TopKItem> = BinaryHeap::with_capacity(k.min(scores.len()));
    for (index, &score) in scores.iter().enumerate() {
        if heap.len() < k {
            heap.push(TopKItem { score, index });
        } else if let Some(worst) = heap.peek() {
            let candidate = TopKItem { score, index };
            if candidate < *worst {
                heap.pop();
                heap.push(candidate);
            }
        }
    }
    let mut out: Vec<(usize, f32)> = heap
        .into_iter()
        .map(|item| (item.index, item.score))
        .collect();
    out.sort_by(|a, b| {
        score_key(a.1)
            .total_cmp(&score_key(b.1))
            .then_with(|| a.0.cmp(&b.0))
    });
    out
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
    fn batch_shape_validation() {
        assert!(F32Batch::new(&[1.0, 2.0, 3.0], 2).is_err());
        assert!(F32Batch::new(&[1.0], 0).is_err());
        assert!(F32Batch::new(&[], 0).is_ok());
        let batch = F32Batch::new(&[1.0, 2.0, 3.0, 4.0], 2).unwrap();
        assert_eq!(batch.rows(), 2);
        assert_eq!(batch.row(1), &[3.0, 4.0]);
    }

    #[test]
    fn distance_batch_matches_per_row_kernels() {
        let dims = 8;
        let data = pseudo_random(64 * dims, 7);
        let query = pseudo_random(dims, 9);
        let batch = F32Batch::new(&data, dims).unwrap();
        for kind in [DistanceKind::Cosine, DistanceKind::L2, DistanceKind::Dot] {
            let mut out = vec![0.0f32; batch.rows()];
            distance_batch(&query, batch, kind, &mut out).unwrap();
            for (i, slot) in out.iter().enumerate() {
                let expected = match kind {
                    DistanceKind::Cosine => f32_slice_distance_cos(&query, batch.row(i)),
                    DistanceKind::L2 => f32_slice_distance_l2(&query, batch.row(i)),
                    DistanceKind::Dot => f32_slice_dot(&query, batch.row(i)),
                };
                assert!(((*slot as f64) - expected).abs() < 1e-6, "{kind:?} row {i}");
            }
        }
        let mut wrong = vec![0.0f32; 3];
        assert_eq!(
            distance_batch(&query, batch, DistanceKind::Cosine, &mut wrong),
            Err(BatchError::OutputLength)
        );
        assert_eq!(
            distance_batch(&query[..2], batch, DistanceKind::Cosine, &mut vec![0.0; 64]),
            Err(BatchError::QueryDims)
        );
    }

    #[test]
    fn project_and_filter_roundtrip() {
        let batch = F32Batch::new(&[1.0, 10.0, 2.0, 20.0, 3.0, 30.0], 2).unwrap();
        let indices = filter_values_gt(&[1.0, 5.0, 2.0], 3.0);
        assert_eq!(indices, vec![1]);
        assert_eq!(project_rows(batch, &indices), vec![2.0, 20.0]);
        assert_eq!(reduce_sum(&[]), 0.0);
        assert_eq!(count_gt(&[0.5, f32::NAN, 2.0], 1.0), 1);
    }

    #[test]
    fn top_k_matches_sorted_oracle() {
        let scores = [3.0f32, f32::NAN, 1.0, 2.0, 1.0, f32::INFINITY, -1.0];
        let got = top_k_smallest(&scores, 3);
        assert_eq!(got, vec![(6, -1.0), (2, 1.0), (4, 1.0)]);
        assert!(top_k_smallest(&scores, 0).is_empty());
        let all = top_k_smallest(&scores, 100);
        assert_eq!(all.len(), scores.len());
        // NaN keys as +inf, tying with +inf by index: index 1 (NaN)
        // precedes index 5 (+inf), both after every finite score.
        assert_eq!(all[all.len() - 1], (5, f32::INFINITY));
        assert_eq!(all[all.len() - 2].0, 1, "NaN in the last tie group");
        let neg_nan = f32::from_bits(0xffc0_0000);
        let with_neg_nan = [neg_nan, -100.0f32, 0.0];
        let got = top_k_smallest(&with_neg_nan, 2);
        assert_eq!(
            got,
            vec![(1, -100.0), (2, 0.0)],
            "negative NaN must not win"
        );
        assert!(top_k_smallest(&[], 5).is_empty());
    }

    #[test]
    fn zero_vector_cosine_conventions() {
        let zeros = [0.0f32; 4];
        let ones = [1.0f32; 4];
        let batch = F32Batch::new(&zeros, 4).unwrap();
        let mut out = [0.0f32; 1];
        distance_batch(&zeros, batch, DistanceKind::Cosine, &mut out).unwrap();
        assert_eq!(out[0], 0.0, "both zero -> 0.0 (existing convention)");
        distance_batch(&ones, batch, DistanceKind::Cosine, &mut out).unwrap();
        assert_eq!(out[0], 1.0, "one zero -> 1.0 (existing convention)");
    }
}
