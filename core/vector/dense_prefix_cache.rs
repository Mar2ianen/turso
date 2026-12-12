//! Dense RAM prefix cache for vector search (T09 slice 1).
//!
//! Stores immutable, generation-stamped segments of row prefixes
//! (first-k f32 coordinates plus prefix/total norms) in RAM so search
//! scans avoid per-row B-tree record decode. The database file stays
//! the only source of truth: segments are rebuildable derived state,
//! never persisted, and are empty after reopen.
//!
//! Validity is conservative by design: a token matches only when
//! generation, snapshot identity, and cache identity all match
//! exactly. Anything else is a miss (caller falls back to the
//! storage path), never a stale serve. Snapshot here mirrors
//! `IndexMethodSnapshotIdentity` without importing index-method types
//! (dependency direction stays vector -> nothing); the MVCC arm
//! drops `transaction_id` because committed-snapshot content is
//! identified by `begin_ts` alone (strictly monotonic).
//!
//! Epoch semantics (slice 1): every admitted publish bumps the
//! generation, so at most one generation is reachable at a time —
//! publishing replaces the epoch for lookup purposes. Older
//! generations may linger physically (counted in `total_bytes`) and
//! are removed FIFO (oldest first) under byte-budget pressure or by
//! `invalidate_all`; that eviction is FIFO, not LRU (`get_prefix`
//! does not update recency). Accounting is payload-only (excludes
//! Vec capacity slack and Arc/deque overhead).
//!
//! Publisher contract: stage only committed rows visible at the
//! token's snapshot, with unique rowids per segment; never publish
//! tx-private/uncommitted writes under a bare `begin_ts`.
//!
//! Arc-holder contract: a cloned `Arc<Segment>` stays readable
//! forever (segments are immutable). Holders must revalidate their
//! token (`validate` or a fresh `segments_for_token` call) before
//! each query/batch; supersession mid-scan is linearized at that
//! validation point, i.e. a scan may serve the snapshot it
//! validated against even if invalidated right after.

use crate::alloc::Vec;
use crate::sync::{Arc, RwLock};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrefixCacheSnapshot {
    Wal {
        checkpoint_sequence: u32,
        max_frame: u64,
    },
    Mvcc {
        begin_ts: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheIdentity {
    pub database_incarnation: u64,
    pub index_runtime_id: u64,
    pub schema_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheToken {
    pub generation: u64,
    pub snapshot: PrefixCacheSnapshot,
    pub identity: CacheIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrefixCacheError {
    InvalidNorm,
    DimensionMismatch,
}

impl std::fmt::Display for PrefixCacheError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidNorm => write!(f, "dense prefix cache: invalid norm"),
            Self::DimensionMismatch => write!(f, "dense prefix cache: dimension mismatch"),
        }
    }
}

impl std::error::Error for PrefixCacheError {}

/// One staged row: rowid, full-vector prefix slice, total norm (f64).
pub struct StagedRow<'a> {
    pub rowid: i64,
    pub prefix: &'a [f32],
    pub total_norm: f64,
}

/// Transaction-private staged segment. Invisible to readers until
/// [DensePrefixCache::publish]; dropping it is the rollback discard.
#[derive(Debug)]
pub struct StagedSegment {
    prefix_len: usize,
    rowids: Vec<i64>,
    prefixes: Vec<f32>,
    prefix_norm_sq: Vec<f32>,
    total_norms: Vec<f32>,
    bytes: usize,
}

#[derive(Debug)]
pub struct Segment {
    token: CacheToken,
    prefix_len: usize,
    rowids: Vec<i64>,
    prefixes: Vec<f32>,
    prefix_norm_sq: Vec<f32>,
    total_norms: Vec<f32>,
}

impl Segment {
    pub fn token(&self) -> CacheToken {
        self.token
    }

    pub fn prefix_len(&self) -> usize {
        self.prefix_len
    }

    pub fn rows(&self) -> usize {
        self.rowids.len()
    }

    /// `(prefix, prefix_norm_sq, total_norm)` for `rowid`, if present.
    pub fn get(&self, rowid: i64) -> Option<(&[f32], f32, f32)> {
        let pos = self.rowids.iter().position(|r| *r == rowid)?;
        let start = pos * self.prefix_len;
        Some((
            &self.prefixes[start..start + self.prefix_len],
            self.prefix_norm_sq[pos],
            self.total_norms[pos],
        ))
    }

    /// Ordered prefix slices in row order (for full scans; random
    /// access by rowid is [Segment::get]).
    pub fn iter_prefixes(&self) -> impl Iterator<Item = &[f32]> {
        self.prefixes.chunks_exact(self.prefix_len)
    }

    /// `(rowid, prefix, prefix_norm_sq, total_norm)` per row, in
    /// staging order. Lengths are equal by construction (`stage`).
    pub fn iter_rows(&self) -> impl Iterator<Item = (i64, &[f32], f32, f32)> {
        self.rowids
            .iter()
            .copied()
            .zip(
                self.prefixes
                    .chunks_exact(self.prefix_len)
                    .zip(self.prefix_norm_sq.iter().copied())
                    .zip(self.total_norms.iter().copied())
                    .map(|((prefix, pn2), tn)| (prefix, pn2, tn)),
            )
            .map(|(rowid, (prefix, pn2, tn))| (rowid, prefix, pn2, tn))
    }

    pub fn bytes(&self) -> usize {
        self.prefixes.len() * std::mem::size_of::<f32>()
            + self.rowids.len() * (std::mem::size_of::<i64>() + 2 * std::mem::size_of::<f32>())
    }
}

fn round_up_f32(x: f64) -> f32 {
    let f = x as f32;
    if (f as f64) < x {
        f32::from_bits(f.to_bits() + 1)
    } else {
        f
    }
}

/// Round toward zero in f32. Used for `prefix_norm_sq`: the T08
/// suffix bound is `total^2 - pn2`, so overestimating `pn2` would
/// underestimate the bound and could prune a true winner; rounding
/// down keeps the bound conservative.
fn round_down_f32(x: f64) -> f32 {
    let f = x as f32;
    if (f as f64) > x {
        f32::from_bits(f.to_bits() - 1)
    } else {
        f
    }
}

struct Inner {
    segments: VecDeque<Arc<Segment>>,
    total_bytes: usize,
}

impl std::fmt::Debug for DensePrefixCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DensePrefixCache")
            .field("budget_bytes", &self.budget_bytes)
            .field("generation", &self.generation())
            .field("total_bytes", &self.total_bytes())
            .finish_non_exhaustive()
    }
}

pub struct DensePrefixCache {
    budget_bytes: usize,
    inner: RwLock<Inner>,
    generation: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    admissions: AtomicU64,
    evictions: AtomicU64,
}

#[allow(dead_code)]
impl DensePrefixCache {
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            budget_bytes,
            inner: RwLock::new(Inner {
                segments: VecDeque::new(),
                total_bytes: 0,
            }),
            generation: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            admissions: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    pub fn total_bytes(&self) -> usize {
        self.inner.read().total_bytes
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Token describing the current generation for `snapshot`/`identity`.
    pub fn current_token(
        &self,
        snapshot: PrefixCacheSnapshot,
        identity: CacheIdentity,
    ) -> CacheToken {
        CacheToken {
            generation: self.generation(),
            snapshot,
            identity,
        }
    }

    /// Build a tx-private staged segment from rows. Validates:
    /// prefix length, unique rowids, finite prefix coordinates,
    /// finite non-negative total norm, and `prefix_norm_sq <=
    /// total_norm^2` (1e-6 relative slack). Total norms are rounded
    /// UP to f32 and prefix norm squares DOWN, so suffix-bound
    /// consumers (T08) stay conservative in both directions.
    pub fn stage(
        &self,
        prefix_len: usize,
        rows: &[StagedRow<'_>],
    ) -> Result<StagedSegment, PrefixCacheError> {
        if prefix_len == 0 {
            return Err(PrefixCacheError::DimensionMismatch);
        }
        let mut rowids = Vec::with_capacity(rows.len());
        let mut prefixes = Vec::with_capacity(rows.len() * prefix_len);
        let mut prefix_norm_sq = Vec::with_capacity(rows.len());
        let mut total_norms = Vec::with_capacity(rows.len());
        let mut seen_rowids = std::collections::HashSet::with_capacity(rows.len());
        for row in rows {
            if row.prefix.len() != prefix_len {
                return Err(PrefixCacheError::DimensionMismatch);
            }
            if !seen_rowids.insert(row.rowid) {
                return Err(PrefixCacheError::DimensionMismatch);
            }
            if !row.total_norm.is_finite() || row.total_norm < 0.0 {
                return Err(PrefixCacheError::InvalidNorm);
            }
            // Prefix coordinates must be finite, and the prefix norm
            // must not exceed the claimed total norm (small relative
            // slack for float summation noise in caller-computed norms).
            let mut pn2 = 0.0f64;
            for v in row.prefix {
                if !v.is_finite() {
                    return Err(PrefixCacheError::InvalidNorm);
                }
                pn2 += (*v as f64) * (*v as f64);
            }
            let total_sq = row.total_norm * row.total_norm;
            if pn2 > total_sq * (1.0 + 1e-6) + 1e-12 {
                return Err(PrefixCacheError::InvalidNorm);
            }
            let total_f32 = round_up_f32(row.total_norm);
            if !total_f32.is_finite() {
                return Err(PrefixCacheError::InvalidNorm);
            }
            rowids.push(row.rowid);
            prefixes.extend_from_slice(row.prefix);
            prefix_norm_sq.push(round_down_f32(pn2));
            total_norms.push(total_f32);
        }
        let bytes = prefixes.len() * std::mem::size_of::<f32>()
            + rowids.len() * (std::mem::size_of::<i64>() + 2 * std::mem::size_of::<f32>());
        Ok(StagedSegment {
            prefix_len,
            rowids,
            prefixes,
            prefix_norm_sq,
            total_norms,
            bytes,
        })
    }

    /// Publish a staged segment under `snapshot`/`identity`.
    /// Returns `(token, admitted)`. An admitted publish bumps the
    /// generation (previous-generation tokens become stale; see the
    /// module epoch semantics) and returns `admitted == true`. A
    /// segment larger than the whole budget is rejected *without*
    /// bumping the generation or evicting anything; the returned
    /// current-generation token has `admitted == false` so callers
    /// can distinguish rejection from admission.
    pub fn publish(
        &self,
        staged: StagedSegment,
        snapshot: PrefixCacheSnapshot,
        identity: CacheIdentity,
    ) -> (CacheToken, bool) {
        if staged.bytes > self.budget_bytes {
            return (self.current_token(snapshot, identity), false);
        }
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let token = CacheToken {
            generation,
            snapshot,
            identity,
        };
        let segment = Arc::new(Segment {
            token,
            prefix_len: staged.prefix_len,
            rowids: staged.rowids,
            prefixes: staged.prefixes,
            prefix_norm_sq: staged.prefix_norm_sq,
            total_norms: staged.total_norms,
        });
        let seg_bytes = segment.bytes();
        {
            let mut inner = self.inner.write();
            inner.total_bytes = inner.total_bytes.saturating_add(seg_bytes);
            inner.segments.push_back(segment);
            while inner.total_bytes > self.budget_bytes {
                let Some(oldest) = inner.segments.pop_front() else {
                    break;
                };
                inner.total_bytes = inner.total_bytes.saturating_sub(oldest.bytes());
                self.evictions.fetch_add(1, Ordering::SeqCst);
            }
        }
        self.admissions.fetch_add(1, Ordering::SeqCst);
        (token, true)
    }

    /// Discard a staged segment (rollback path): staged data was never
    /// visible, so dropping it is the complete discard.
    pub fn discard_staged(&self, _staged: StagedSegment) {}

    /// Invalidate everything published so far: generation bump
    /// (outstanding tokens go stale) and all physically retained
    /// segments are dropped immediately (counted as evictions).
    /// Holders of `Arc<Segment>` clones are governed by the
    /// module Arc-holder contract.
    pub fn invalidate_all(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let mut inner = self.inner.write();
        let evicted = inner.segments.len() as u64;
        inner.segments.clear();
        inner.total_bytes = 0;
        self.evictions.fetch_add(evicted, Ordering::SeqCst);
    }

    /// True iff `token` is the current generation for exactly this
    /// snapshot and identity.
    pub fn validate(
        &self,
        token: &CacheToken,
        snapshot: PrefixCacheSnapshot,
        identity: CacheIdentity,
    ) -> bool {
        token.generation == self.generation()
            && token.snapshot == snapshot
            && token.identity == identity
    }

    /// Prefix+norms for `rowid` iff a segment matching `token` holds it.
    pub fn get_prefix(&self, token: &CacheToken, rowid: i64) -> Option<(Arc<Vec<f32>>, f32, f32)> {
        if token.generation != self.generation() {
            self.misses.fetch_add(1, Ordering::SeqCst);
            return None;
        }
        let inner = self.inner.read();
        // Recheck under the lock: publish/invalidate bump the
        // generation before taking the write lock, so a bump that
        // raced the first check is visible here and the reader
        // linearizes after it (miss) instead of serving stale.
        if token.generation != self.generation() {
            self.misses.fetch_add(1, Ordering::SeqCst);
            return None;
        }
        for segment in inner.segments.iter() {
            if segment.token == *token {
                if let Some((prefix, pn2, tn)) = segment.get(rowid) {
                    self.hits.fetch_add(1, Ordering::SeqCst);
                    return Some((Arc::new(prefix.to_vec()), pn2, tn));
                }
            }
        }
        self.misses.fetch_add(1, Ordering::SeqCst);
        None
    }

    /// Snapshot of segments matching `token` for lock-free scanning.
    pub fn segments_for_token(&self, token: &CacheToken) -> Vec<Arc<Segment>> {
        if token.generation != self.generation() {
            return Vec::new();
        }
        let inner = self.inner.read();
        // Recheck under the lock (see get_prefix).
        if token.generation != self.generation() {
            return Vec::new();
        }
        inner
            .segments
            .iter()
            .filter(|s| s.token == *token)
            .cloned()
            .collect()
    }

    pub fn stats(&self) -> (u64, u64, u64, u64) {
        (
            self.hits.load(Ordering::SeqCst),
            self.misses.load(Ordering::SeqCst),
            self.admissions.load(Ordering::SeqCst),
            self.evictions.load(Ordering::SeqCst),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(incarnation: u64) -> CacheIdentity {
        CacheIdentity {
            database_incarnation: incarnation,
            index_runtime_id: 42,
            schema_generation: 3,
        }
    }

    fn staged<'a>(cache: &DensePrefixCache, rows: Vec<(i64, &'a [f32], f64)>) -> StagedSegment {
        let staged_rows: Vec<StagedRow<'_>> = rows
            .into_iter()
            .map(|(rowid, prefix, total_norm)| StagedRow {
                rowid,
                prefix,
                total_norm,
            })
            .collect();
        cache.stage(2, &staged_rows).unwrap()
    }

    #[test]
    fn stale_generation_and_snapshot_rejected() {
        let cache = DensePrefixCache::new(1_000_000);
        let snap = PrefixCacheSnapshot::Wal {
            checkpoint_sequence: 1,
            max_frame: 100,
        };
        let data = [1.0f32, 2.0];
        let seg = staged(&cache, vec![(7, &data[..], 3.0)]);
        let (token, admitted) = cache.publish(seg, snap, identity(1));
        assert!(admitted);
        assert!(cache.validate(&token, snap, identity(1)));
        assert!(cache.get_prefix(&token, 7).is_some());
        // Wrong snapshot / identity / generation all miss.
        let other_snap = PrefixCacheSnapshot::Wal {
            checkpoint_sequence: 2,
            max_frame: 100,
        };
        assert!(!cache.validate(&token, other_snap, identity(1)));
        assert!(!cache.validate(&token, snap, identity(2)));
        let wrong_identity = CacheToken {
            identity: identity(2),
            ..token
        };
        assert!(cache.get_prefix(&wrong_identity, 7).is_none());
        assert!(cache.get_prefix(&token, 999).is_none());
        let mvcc_token = CacheToken {
            generation: token.generation,
            snapshot: PrefixCacheSnapshot::Mvcc { begin_ts: 10 },
            identity: identity(1),
        };
        assert!(cache.get_prefix(&mvcc_token, 7).is_none());
        // Invalidate makes the token stale.
        cache.invalidate_all();
        assert!(!cache.validate(&token, snap, identity(1)));
        assert!(cache.get_prefix(&token, 7).is_none());
        assert!(cache.segments_for_token(&token).is_empty());
    }

    #[test]
    fn discard_staged_leaves_published_state_untouched() {
        let cache = DensePrefixCache::new(1_000_000);
        let snap = PrefixCacheSnapshot::Mvcc { begin_ts: 5 };
        let a = [1.0f32, 0.0];
        let (token, admitted) =
            cache.publish(staged(&cache, vec![(1, &a[..], 1.0)]), snap, identity(9));
        assert!(admitted);
        let gen_before = cache.generation();
        cache.discard_staged(staged(&cache, vec![(2, &a[..], 1.0)]));
        assert_eq!(cache.generation(), gen_before);
        assert!(cache.get_prefix(&token, 1).is_some());
        assert!(cache.get_prefix(&token, 2).is_none());
    }

    #[test]
    fn byte_budget_fifo_eviction_and_oversize_preserves_prior() {
        // One row at prefix_len 2 = 8 B prefix + 16 B side arrays = 24 B.
        let cache = DensePrefixCache::new(32);
        let snap = PrefixCacheSnapshot::Mvcc { begin_ts: 1 };
        let data = [1.0f32, 2.0];
        let (t1, admitted) =
            cache.publish(staged(&cache, vec![(1, &data[..], 3.0)]), snap, identity(1));
        assert!(admitted);
        let (prefix, pn2, tn) = cache.get_prefix(&t1, 1).expect("row 1 present");
        assert_eq!(&*prefix, &[1.0, 2.0]);
        assert_eq!(pn2, 5.0);
        assert_eq!(tn, 3.0);
        let (t2, admitted) =
            cache.publish(staged(&cache, vec![(2, &data[..], 3.0)]), snap, identity(1));
        assert!(admitted);
        // Previous generation tokens are stale after the next publish.
        assert!(cache.get_prefix(&t1, 1).is_none());
        assert!(cache.get_prefix(&t2, 2).is_some());
        // FIFO eviction of the physically retained dead generation
        // actually happened: 24 + 24 > 32, oldest popped.
        assert_eq!(cache.stats().3, 1, "one FIFO eviction expected");
        assert_eq!(cache.total_bytes(), 24);
        // Oversize single segment: rejected without generation bump,
        // eviction, or invalidation of the current token.
        let big: Vec<f32> = vec![0.0; 64];
        let big_rows = vec![StagedRow {
            rowid: 3,
            prefix: &big[..64],
            total_norm: 1.0,
        }];
        let big_seg = cache.stage(64, &big_rows).unwrap();
        let gen_before = cache.generation();
        let (_token, admitted) = cache.publish(big_seg, snap, identity(1));
        assert!(!admitted);
        assert_eq!(cache.generation(), gen_before);
        assert_eq!(cache.total_bytes(), 24);
        assert!(
            cache.get_prefix(&t2, 2).is_some(),
            "rejected oversize publish must not invalidate the prior token"
        );
    }

    #[test]
    fn stage_rejects_invalid_rows_and_rounds_norms_conservatively() {
        let cache = DensePrefixCache::new(1_000_000);
        let nan_prefix = [f32::NAN, 0.0];
        assert!(matches!(
            cache.stage(
                2,
                &[StagedRow {
                    rowid: 1,
                    prefix: &nan_prefix,
                    total_norm: 1.0,
                }]
            ),
            Err(PrefixCacheError::InvalidNorm)
        ));
        assert!(matches!(
            cache.stage(
                2,
                &[StagedRow {
                    rowid: 1,
                    prefix: &[f32::INFINITY, 0.0],
                    total_norm: 1.0,
                }]
            ),
            Err(PrefixCacheError::InvalidNorm)
        ));
        // prefix norm exceeds claimed total norm.
        assert!(matches!(
            cache.stage(
                2,
                &[StagedRow {
                    rowid: 1,
                    prefix: &[3.0, 4.0],
                    total_norm: 1.0,
                }]
            ),
            Err(PrefixCacheError::InvalidNorm)
        ));
        // Finite f64 norm that overflows f32 on round-up.
        assert!(matches!(
            cache.stage(
                2,
                &[StagedRow {
                    rowid: 1,
                    prefix: &[0.0, 0.0],
                    total_norm: 1e300,
                }]
            ),
            Err(PrefixCacheError::InvalidNorm)
        ));
        assert!(matches!(
            cache.stage(
                2,
                &[StagedRow {
                    rowid: 1,
                    prefix: &[0.0, 0.0],
                    total_norm: -1.0,
                }]
            ),
            Err(PrefixCacheError::InvalidNorm)
        ));
        // Duplicate rowids rejected.
        assert!(matches!(
            cache.stage(
                2,
                &[
                    StagedRow {
                        rowid: 1,
                        prefix: &[0.0, 0.0],
                        total_norm: 0.0,
                    },
                    StagedRow {
                        rowid: 1,
                        prefix: &[0.0, 0.0],
                        total_norm: 0.0,
                    },
                ]
            ),
            Err(PrefixCacheError::DimensionMismatch)
        ));
        // Stored norms: pn2 rounded down (<= f64 sum), total exact here.
        let rows_data = [0.1f32, 0.2f32];
        let seg = cache
            .stage(
                2,
                &[StagedRow {
                    rowid: 9,
                    prefix: &rows_data,
                    total_norm: 1.0,
                }],
            )
            .unwrap();
        let snap = PrefixCacheSnapshot::Mvcc { begin_ts: 3 };
        let (token, admitted) = cache.publish(seg, snap, identity(1));
        assert!(admitted);
        let (_prefix, pn2, tn) = cache.get_prefix(&token, 9).unwrap();
        let exact = (rows_data[0] as f64) * (rows_data[0] as f64)
            + (rows_data[1] as f64) * (rows_data[1] as f64);
        assert!(
            (pn2 as f64) <= exact,
            "pn2 must round down: {pn2} vs {exact}"
        );
        assert_eq!(tn, 1.0);
    }

    #[test]
    fn concurrent_publish_and_readers_never_serve_wrong_row() {
        let cache = Arc::new(DensePrefixCache::new(1_000_000));
        let snap = PrefixCacheSnapshot::Mvcc { begin_ts: 7 };
        let rows: Vec<Vec<f32>> = (0..16).map(|i| vec![i as f32, 1.0]).collect();
        let make_seg = |cache: &DensePrefixCache| {
            let staged_rows: Vec<StagedRow<'_>> = rows
                .iter()
                .enumerate()
                .map(|(i, p)| StagedRow {
                    rowid: i as i64,
                    prefix: p,
                    total_norm: 16.0,
                })
                .collect();
            cache.stage(2, &staged_rows).unwrap()
        };
        let (token0, admitted) = cache.publish(make_seg(&cache), snap, identity(4));
        assert!(admitted);
        // Cloned-segment readers (Arc-holder contract): rows must
        // match their rowids exactly.
        let segments = cache.segments_for_token(&token0);
        assert_eq!(segments.len(), 1);
        let seg = segments[0].clone();
        std::thread::scope(|scope| {
            // Writer: repeated publishes bump generations.
            let writer_cache = cache.clone();
            let writer_rows = &rows;
            scope.spawn(move || {
                for _ in 0..50 {
                    let staged_rows: Vec<StagedRow<'_>> = writer_rows
                        .iter()
                        .enumerate()
                        .map(|(i, p)| StagedRow {
                            rowid: i as i64,
                            prefix: p,
                            total_norm: 16.0,
                        })
                        .collect();
                    let seg = writer_cache.stage(2, &staged_rows).unwrap();
                    let (_t, admitted) = writer_cache.publish(seg, snap, identity(4));
                    assert!(admitted);
                }
            });
            // Readers through get_prefix with the original token:
            // any Some must carry exactly the requested row's data.
            for _ in 0..4 {
                let reader_cache = cache.clone();
                scope.spawn(move || {
                    for iter in 0..200i64 {
                        let rowid = iter % 16;
                        if let Some((prefix, pn2, tn)) = reader_cache.get_prefix(&token0, rowid) {
                            assert_eq!(prefix[0], rowid as f32);
                            assert_eq!(prefix[1], 1.0);
                            assert!((pn2 as f64) <= (rowid * rowid + 1) as f64);
                            assert_eq!(tn, 16.0);
                        }
                    }
                });
            }
            for rowid in 0..16i64 {
                let (prefix, _, _) = seg.get(rowid).expect("row present");
                assert_eq!(prefix[0], rowid as f32);
                assert_eq!(prefix[1], 1.0);
            }
            assert!(seg.get(9999).is_none());
        });
    }
}
