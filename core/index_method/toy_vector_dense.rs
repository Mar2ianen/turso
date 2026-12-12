//! Dense f32 vector index method (T10 slice 1).
//!
//! Matches `ORDER BY vector_distance_{cos,l2,dot}(col, ?) [LIMIT ?]`
//! queries (both argument orders) for tables whose indexed column
//! holds Float32Dense vectors.
//!
//! Exactness contract:
//! - With no WITH options the method is **exact**: every row is
//!   scored with the scalar distance functions and results are
//!   identical to a full scan + sorter (ties broken by rowid).
//! - Approximation is opt-in at index creation only:
//!   `WITH (oversample = N, prefix = K)`. In approx mode a prefix
//!   pre-ranking (memcpy-free segment scan over the T09 dense prefix
//!   cache) selects `max(limit, limit * N)` candidates; only those
//!   are reranked with exact distances. Reported distances are
//!   always exact scalar distances. `EXPLAIN QUERY PLAN` discloses
//!   approx mode via the attachment's `eqp_suffix`.
//! - `NOT INDEXED` always falls back to the exact scan+sort path.
//!
//! The RAM prefix cache is derived state only (the table is the
//! source of truth): it is built lazily on the first query under a
//! snapshot token (WAL `(checkpoint_sequence, max_frame)` or MVCC
//! `begin_ts`, plus database incarnation / index runtime id /
//! schema generation), invalidated on any write through this
//! method's cursor, and rebuilt on token mismatch. A cache miss
//! degrades to a storage scan inside the cursor; stale data is
//! never served.

use std::collections::VecDeque;

use crate::ast;
use crate::numeric::Numeric;

use crate::index_method::{
    parse_patterns, BackingSchema, IndexMethod, IndexMethodAttachment, IndexMethodConfiguration,
    IndexMethodContext, IndexMethodCostContext, IndexMethodCostEstimate, IndexMethodCursor,
    IndexMethodDefinition, IndexMethodSnapshotIdentity, TOY_VECTOR_DENSE_INDEX_METHOD_NAME,
};
use crate::return_if_io;
use crate::storage::btree::CursorTrait;
use crate::sync::Arc;
use crate::types::{IOResult, IOResultOr, ImmutableRecord, SeekResult, ValueRef};
use crate::vector::dense_prefix_cache::{
    CacheIdentity, DensePrefixCache, PrefixCacheSnapshot, StagedRow,
};
use crate::vector::matryoshka::prefix_cosine_f32;
use crate::vector::operations;
use crate::vector::vector_types::{Vector, VectorType};
use crate::{LimboError, Result, Value};

/// RAM budget for one dense index's prefix cache (derived state).
const DENSE_CACHE_BUDGET_BYTES: usize = 256 * 1024 * 1024;
const DEFAULT_PREFIX: usize = 128;

#[derive(Debug)]
pub struct VectorDenseIndexMethod;

#[derive(Debug)]
pub struct VectorDenseIndexMethodAttachment {
    configuration: IndexMethodConfiguration,
    patterns: Vec<ast::Select>,
    cache: Arc<DensePrefixCache>,
    oversample: Option<usize>,
    prefix: usize,
    prefix_explicit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Metric {
    Cos,
    L2,
    Dot,
}

impl Metric {
    fn from_pattern_idx(idx: usize) -> Self {
        match idx / 2 {
            0 => Metric::Cos,
            1 => Metric::L2,
            _ => Metric::Dot,
        }
    }
}

fn parse_with_usize(
    configuration: &IndexMethodConfiguration,
    name: &str,
    default: Option<usize>,
) -> Result<Option<usize>> {
    match configuration.parameters.get(name) {
        None => Ok(default),
        Some(&Value::Numeric(Numeric::Integer(v))) if v >= 0 => Ok(Some(v as usize)),
        Some(&Value::Numeric(Numeric::Float(v))) if f64::from(v) >= 0.0 => {
            Ok(Some(f64::from(v) as usize))
        }
        Some(_) => Err(LimboError::InvalidArgument(format!(
            "toy_vector_dense: WITH parameter {name} must be a non-negative integer"
        ))),
    }
}

impl IndexMethod for VectorDenseIndexMethod {
    fn attach(
        &self,
        dialect: &dyn crate::dialect::Dialect,
        configuration: &IndexMethodConfiguration,
    ) -> Result<Arc<dyn IndexMethodAttachment>> {
        let prefix_explicit = configuration.parameters.contains_key("prefix");
        let prefix = parse_with_usize(configuration, "prefix", Some(DEFAULT_PREFIX))?
            .expect("default provided");
        if prefix == 0 {
            return Err(LimboError::InvalidArgument(
                "toy_vector_dense: WITH parameter prefix must be positive".to_string(),
            ));
        }
        let oversample = parse_with_usize(configuration, "oversample", None)?;
        let col = &configuration.columns[0].name;
        let table = &configuration.table_name;
        let mut pattern_texts = Vec::new();
        for (func, order) in [
            ("vector_distance_cos", "ASC"),
            ("vector_distance_l2", "ASC"),
            ("vector_distance_dot", "DESC"),
        ] {
            pattern_texts.push(format!(
                "SELECT {func}({col}, ?) as distance FROM {table} ORDER BY distance {order} LIMIT ?"
            ));
            pattern_texts.push(format!(
                "SELECT {func}(?, {col}) as distance FROM {table} ORDER BY distance {order} LIMIT ?"
            ));
        }
        let refs: Vec<&str> = pattern_texts.iter().map(|s| s.as_str()).collect();
        Ok(Arc::new(VectorDenseIndexMethodAttachment {
            configuration: configuration.clone(),
            patterns: parse_patterns(dialect, &refs)?,
            cache: Arc::new(DensePrefixCache::new(DENSE_CACHE_BUDGET_BYTES)),
            oversample,
            prefix,
            prefix_explicit,
        }))
    }
}

impl IndexMethodAttachment for VectorDenseIndexMethodAttachment {
    fn definition<'a>(&'a self) -> IndexMethodDefinition<'a> {
        IndexMethodDefinition {
            method_name: TOY_VECTOR_DENSE_INDEX_METHOD_NAME,
            table_name: &self.configuration.table_name,
            index_name: &self.configuration.index_name,
            patterns: self.patterns.as_slice(),
            backing_btree: false,
            results_materialized: true,
            // No backing store: all persistent state is the table itself,
            // and the RAM cache is invalidated on every write, so there
            // are no transactional conflicts to declare (sparse precedent).
            mvcc_support: super::IndexMethodMvccSupport::TransactionalBackingStore,
        }
    }

    fn init(&self) -> Result<Box<dyn IndexMethodCursor>> {
        Ok(Box::new(VectorDenseIndexMethodCursor::new(
            self.configuration.clone(),
            self.cache.clone(),
            self.oversample,
            self.prefix,
            self.prefix_explicit,
        )))
    }

    fn backing_schema(&self) -> BackingSchema {
        BackingSchema::new(Vec::new(), Vec::new())
    }

    fn eqp_suffix(&self) -> &str {
        // Static literals only; approx mode is disclosed in EQP.
        match self.oversample {
            Some(_) => " (approx)",
            None => "",
        }
    }
}

/// One row read during a cache build scan.
#[derive(Debug)]
struct BuildRow {
    rowid: i64,
    prefix: Vec<f32>,
    total_norm: f64,
}

#[derive(Debug)]
enum SearchStep {
    /// Parse registers, validate token, consult cache.
    Start,
    /// Rewind the main table cursor for a cache build scan.
    BuildRewind,
    /// Read the row at the main cursor into `build_rows`.
    BuildRead,
    /// Advance the main cursor after a build read.
    BuildNext,
    /// Stage + publish the built segment (or fall back to build rows).
    BuildFinish,
    /// Rerank candidate `idx` by seeking its rowid.
    RerankSeek { idx: usize },
    /// Score the row at the main cursor for candidate `idx`.
    RerankRead { idx: usize },
    /// Sort/truncate/materialize results.
    Finish,
}

#[derive(Debug)]
struct Search {
    metric: Metric,
    /// Owned query vector (for exact rerank) and its f32 coordinates.
    query: Vector<'static>,
    query_f32: Vec<f32>,
    limit: i64,
    step: SearchStep,
    /// Rows collected by a build scan on cache miss.
    build_rows: Vec<BuildRow>,
    /// Ranked candidate rowids to rerank.
    candidates: Vec<i64>,
    /// Exact (distance, rowid) scores collected during rerank.
    scored: Vec<(f64, i64)>,
}

pub struct VectorDenseIndexMethodCursor {
    configuration: IndexMethodConfiguration,
    cache: Arc<DensePrefixCache>,
    oversample: Option<usize>,
    prefix: usize,
    prefix_explicit: bool,
    /// Effective prefix for the in-flight search (default clamped to dims).
    effective_prefix: usize,
    /// Transaction mode captured at open_read. Cache publishes are
    /// only allowed in Read mode: publishing a segment built from a
    /// write transaction's uncommitted rows under the last-committed
    /// WAL position (or an MVCC begin_ts that survives savepoint
    /// rollback) would poison later readers after rollback.
    tx_mode: Option<super::IndexMethodTransactionMode>,
    main_btree: Option<Box<dyn CursorTrait>>,
    snapshot: Option<PrefixCacheSnapshot>,
    identity: Option<CacheIdentity>,
    search_state: Option<Search>,
    search_result: VecDeque<(i64, f64)>,
}

impl std::fmt::Debug for VectorDenseIndexMethodCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VectorDenseIndexMethodCursor")
            .field("table", &self.configuration.table_name)
            .field("oversample", &self.oversample)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl VectorDenseIndexMethodCursor {
    pub fn new(
        configuration: IndexMethodConfiguration,
        cache: Arc<DensePrefixCache>,
        oversample: Option<usize>,
        prefix: usize,
        prefix_explicit: bool,
    ) -> Self {
        Self {
            configuration,
            cache,
            oversample,
            prefix,
            prefix_explicit,
            effective_prefix: prefix,
            tx_mode: None,
            main_btree: None,
            snapshot: None,
            identity: None,
            search_state: None,
            search_result: VecDeque::new(),
        }
    }
}

/// Decode the dense vector at `column_idx` of `record`.
/// Errors mirror the scalar distance functions.
fn decode_dense_vector<'a>(
    record: &'a ImmutableRecord,
    column_idx: usize,
    owned: &'a mut Option<Vector<'static>>,
) -> Result<Vector<'a>> {
    let value = record.get_value(column_idx)?;
    let ValueRef::Blob(data) = value else {
        return Err(LimboError::ConversionError(
            "Invalid vector type".to_string(),
        ));
    };
    // Borrowed slices avoid a copy per row, but f32 accessors
    // require 4-byte alignment; record payloads are not
    // guaranteed aligned, so fall back to an owned copy.
    let vector = if data.as_ptr() as usize % 4 == 0 {
        Vector::from_slice(data)?
    } else {
        *owned = Some(Vector::from_slice_owned(data)?);
        owned.take().expect("just set")
    };
    if !matches!(vector.vector_type, VectorType::Float32Dense) {
        return Err(LimboError::ConversionError(
            "Vectors must be of the same type".to_string(),
        ));
    }
    Ok(vector)
}

fn exact_distance(metric: Metric, stored: &Vector, query: &Vector) -> Result<f64> {
    match metric {
        Metric::Cos => operations::distance_cos::vector_distance_cos(stored, query),
        Metric::L2 => operations::distance_l2::vector_distance_l2(stored, query),
        Metric::Dot => operations::distance_dot::vector_distance_dot(stored, query),
    }
}

/// Prefix pre-score where higher is always better.
fn prefix_score(metric: Metric, query_prefix: &[f32], prefix: &[f32], pn2: f32) -> f64 {
    match metric {
        Metric::Cos => prefix_cosine_f32(query_prefix, prefix),
        Metric::Dot => query_prefix
            .iter()
            .zip(prefix.iter())
            .map(|(q, d)| (*q as f64) * (*d as f64))
            .sum(),
        Metric::L2 => {
            let qpn2: f64 = query_prefix.iter().map(|q| (*q as f64) * (*q as f64)).sum();
            let dot: f64 = query_prefix
                .iter()
                .zip(prefix.iter())
                .map(|(q, d)| (*q as f64) * (*d as f64))
                .sum();
            -((qpn2 + pn2 as f64) - 2.0 * dot)
        }
    }
}

fn rank_candidates(
    search: &mut Search,
    rows: Vec<(i64, Vec<f32>, f32, f32)>,
    prefix: usize,
    oversample: Option<usize>,
) {
    let qprefix = &search.query_f32[..prefix.min(search.query_f32.len())];
    let limit = if search.limit < 0 {
        rows.len()
    } else {
        search.limit as usize
    };
    let want = match oversample {
        None => rows.len(),
        Some(factor) => rows.len().min(limit.saturating_mul(factor).max(limit)),
    };
    if want >= rows.len() {
        search.candidates = rows.into_iter().map(|(rowid, _, _, _)| rowid).collect();
        return;
    }
    let mut scored: Vec<(f64, i64)> = rows
        .iter()
        .map(|(rowid, prefix_row, pn2, _)| {
            (
                prefix_score(search.metric, qprefix, prefix_row, *pn2),
                *rowid,
            )
        })
        .collect();
    // Higher prefix score first; ties broken by rowid for determinism.
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(want);
    search.candidates = scored.into_iter().map(|(_, rowid)| rowid).collect();
}

impl IndexMethodCursor for VectorDenseIndexMethodCursor {
    fn create(&mut self, _context: &IndexMethodContext) -> IOResultOr<()> {
        Ok(IOResult::Done(()))
    }

    fn destroy(&mut self, _context: &IndexMethodContext) -> IOResultOr<()> {
        Ok(IOResult::Done(()))
    }

    fn open_read(&mut self, context: &IndexMethodContext) -> IOResultOr<()> {
        self.tx_mode = Some(context.transaction_mode());
        self.search_state = None;
        self.search_result.clear();
        self.main_btree = Some(context.open_table_cursor(&self.configuration.table_name)?);
        self.snapshot = Some(match context.snapshot() {
            IndexMethodSnapshotIdentity::Wal {
                checkpoint_sequence,
                max_frame,
            } => PrefixCacheSnapshot::Wal {
                checkpoint_sequence,
                max_frame,
            },
            IndexMethodSnapshotIdentity::Mvcc {
                begin_timestamp, ..
            } => PrefixCacheSnapshot::Mvcc {
                begin_ts: begin_timestamp,
            },
        });
        self.identity = Some(CacheIdentity {
            database_incarnation: context.database().incarnation,
            index_runtime_id: context.index().runtime_id,
            schema_generation: context.schema_generation(),
        });
        Ok(IOResult::Done(()))
    }

    fn open_write(&mut self, _context: &IndexMethodContext) -> IOResultOr<()> {
        Ok(IOResult::Done(()))
    }

    fn insert(&mut self, _values: &[crate::vdbe::Register]) -> IOResultOr<()> {
        // Derived RAM state only: any write invalidates the epoch.
        self.cache.invalidate_all();
        Ok(IOResult::Done(()))
    }

    fn delete(&mut self, _values: &[crate::vdbe::Register]) -> IOResultOr<()> {
        self.cache.invalidate_all();
        Ok(IOResult::Done(()))
    }

    fn on_transaction_rolled_back(&mut self, _context: &IndexMethodContext) {
        self.cache.invalidate_all();
    }

    fn on_savepoint_rolled_back(&mut self, _context: &IndexMethodContext) {
        self.cache.invalidate_all();
    }

    fn abort_statement(&mut self, _context: &IndexMethodContext) {
        self.cache.invalidate_all();
    }

    fn close(&mut self, _context: &IndexMethodContext) {
        self.main_btree = None;
        self.search_state = None;
        self.search_result.clear();
        self.tx_mode = None;
    }

    fn query_start(&mut self, values: &[crate::vdbe::Register]) -> IOResultOr<bool> {
        let Some(main) = &mut self.main_btree else {
            return Err(
                LimboError::InternalError("dense index cursor must be opened".to_string()).into(),
            );
        };
        if self.search_state.is_none() {
            let pattern_idx = values
                .first()
                .and_then(|r| r.get_value().as_int())
                .ok_or_else(|| {
                    LimboError::InternalError("dense index: missing pattern index".to_string())
                })? as usize;
            let Some(blob) = values.get(1).and_then(|r| r.get_value().to_blob()) else {
                return Err(LimboError::ConversionError("Invalid vector type".to_string()).into());
            };
            let limit = values
                .get(2)
                .and_then(|r| r.get_value().as_int())
                .ok_or_else(|| {
                    LimboError::InternalError("dense index: missing limit parameter".to_string())
                })?;
            let query = Vector::from_slice_owned(blob)?;
            if !matches!(query.vector_type, VectorType::Float32Dense) {
                return Err(LimboError::ConversionError(
                    "Vectors must be of the same type".to_string(),
                )
                .into());
            }
            if self.prefix_explicit && self.prefix > query.dims {
                return Err(LimboError::InvalidArgument(format!(
                    "toy_vector_dense: prefix {} exceeds vector dimensions {}",
                    self.prefix, query.dims
                ))
                .into());
            }
            self.effective_prefix = self.prefix.min(query.dims);
            let query_f32 = query.as_f32_slice().to_vec();
            self.search_state = Some(Search {
                metric: Metric::from_pattern_idx(pattern_idx),
                query,
                query_f32,
                limit,
                step: SearchStep::Start,
                build_rows: Vec::new(),
                candidates: Vec::new(),
                scored: Vec::new(),
            });
        }
        let search = self.search_state.as_mut().expect("search initialized");
        loop {
            match search.step {
                SearchStep::Start => {
                    let token = self.cache.current_token(
                        self.snapshot.ok_or_else(|| {
                            LimboError::InternalError("dense index cursor not opened".to_string())
                        })?,
                        self.identity.ok_or_else(|| {
                            LimboError::InternalError("dense index cursor not opened".to_string())
                        })?,
                    );
                    let segments = self.cache.segments_for_token(&token);
                    let hit = segments
                        .iter()
                        .find(|s| s.prefix_len() == self.effective_prefix);
                    if let Some(segment) = hit {
                        let rows: Vec<(i64, Vec<f32>, f32, f32)> = segment
                            .iter_rows()
                            .map(|(rowid, prefix, pn2, tn)| (rowid, prefix.to_vec(), pn2, tn))
                            .collect();
                        rank_candidates(search, rows, self.effective_prefix, self.oversample);
                        search.step = SearchStep::RerankSeek { idx: 0 };
                    } else {
                        search.step = SearchStep::BuildRewind;
                    }
                }
                SearchStep::BuildRewind => {
                    return_if_io!(main.rewind());
                    search.step = SearchStep::BuildRead;
                }
                SearchStep::BuildRead => {
                    if !main.has_record() {
                        search.step = SearchStep::BuildFinish;
                        continue;
                    }
                    let Some(rowid) = return_if_io!(main.rowid()) else {
                        return Err(LimboError::Corrupt(
                            "dense index: row without rowid".to_string(),
                        )
                        .into());
                    };
                    let record = return_if_io!(main.record());
                    let Some(record) = record else {
                        return Err(LimboError::Corrupt(
                            "toy_vector_dense corrupted: row missing during build scan".to_string(),
                        )
                        .into());
                    };
                    let mut owned = None;
                    let vector = decode_dense_vector(
                        record,
                        self.configuration.columns[0].pos_in_table,
                        &mut owned,
                    )?;
                    if vector.dims != search.query.dims {
                        return Err(LimboError::ConversionError(
                            "Vectors must have the same dimensions".to_string(),
                        )
                        .into());
                    }
                    let full = vector.as_f32_slice();
                    let total_norm: f64 = full
                        .iter()
                        .map(|v| (*v as f64) * (*v as f64))
                        .sum::<f64>()
                        .sqrt();
                    search.build_rows.push(BuildRow {
                        rowid,
                        prefix: full[..self.effective_prefix].to_vec(),
                        total_norm,
                    });
                    search.step = SearchStep::BuildNext;
                }
                SearchStep::BuildNext => {
                    return_if_io!(main.next());
                    search.step = SearchStep::BuildRead;
                }
                SearchStep::BuildFinish => {
                    let snapshot = self.snapshot.ok_or_else(|| {
                        LimboError::InternalError("dense index cursor not opened".to_string())
                    })?;
                    let identity = self.identity.ok_or_else(|| {
                        LimboError::InternalError("dense index cursor not opened".to_string())
                    })?;
                    let staged_rows: Vec<StagedRow<'_>> = search
                        .build_rows
                        .iter()
                        .map(|r| StagedRow {
                            rowid: r.rowid,
                            prefix: &r.prefix,
                            total_norm: r.total_norm,
                        })
                        .collect();
                    // Never publish rows built from a write
                    // transaction: its snapshot token is the last
                    // committed position, so rolled-back writes
                    // would poison post-rollback readers (B1).
                    // The current query still ranks from build_rows.
                    let publishable = self.tx_mode == Some(super::IndexMethodTransactionMode::Read);
                    match self.cache.stage(self.effective_prefix, &staged_rows) {
                        Ok(staged) if publishable => {
                            let _ = self.cache.publish(staged, snapshot, identity);
                        }
                        Ok(_) => {}
                        Err(e) if publishable => {
                            return Err(LimboError::ConversionError(e.to_string()).into());
                        }
                        Err(_) => {}
                    }
                    let rows: Vec<(i64, Vec<f32>, f32, f32)> = search
                        .build_rows
                        .iter()
                        .map(|r| {
                            let pn2: f64 = r.prefix.iter().map(|v| (*v as f64) * (*v as f64)).sum();
                            (r.rowid, r.prefix.clone(), pn2 as f32, r.total_norm as f32)
                        })
                        .collect();
                    rank_candidates(search, rows, self.effective_prefix, self.oversample);
                    search.step = SearchStep::RerankSeek { idx: 0 };
                }
                SearchStep::RerankSeek { idx } => {
                    if idx >= search.candidates.len() {
                        search.step = SearchStep::Finish;
                        continue;
                    }
                    let rowid = search.candidates[idx];
                    let result = return_if_io!(main.seek(
                        crate::types::SeekKey::TableRowId(rowid),
                        crate::types::SeekOp::GE { eq_only: true },
                    ));
                    if !matches!(result, SeekResult::Found) {
                        return Err(LimboError::Corrupt(
                            "toy_vector_dense corrupted: candidate rowid not in main table"
                                .to_string(),
                        )
                        .into());
                    }
                    search.step = SearchStep::RerankRead { idx };
                }
                SearchStep::RerankRead { idx } => {
                    let record = return_if_io!(main.record());
                    let Some(record) = record else {
                        return Err(LimboError::Corrupt(
                            "toy_vector_dense corrupted: candidate row missing".to_string(),
                        )
                        .into());
                    };
                    let mut owned = None;
                    let vector = decode_dense_vector(
                        record,
                        self.configuration.columns[0].pos_in_table,
                        &mut owned,
                    )?;
                    if vector.dims != search.query.dims {
                        return Err(LimboError::ConversionError(
                            "Vectors must have the same dimensions".to_string(),
                        )
                        .into());
                    }
                    let distance = exact_distance(search.metric, &vector, &search.query)?;
                    search.scored.push((distance, search.candidates[idx]));
                    search.step = SearchStep::RerankSeek { idx: idx + 1 };
                }
                SearchStep::Finish => {
                    let metric = search.metric;
                    let mut scored = std::mem::take(&mut search.scored);
                    match metric {
                        Metric::Dot => {
                            scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                        }
                        Metric::Cos | Metric::L2 => {
                            scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                        }
                    }
                    if search.limit >= 0 {
                        scored.truncate(search.limit as usize);
                    }
                    self.search_result = scored.into_iter().map(|(d, rowid)| (rowid, d)).collect();
                    self.search_state = None;
                    return Ok(IOResult::Done(!self.search_result.is_empty()));
                }
            }
        }
    }

    fn query_rowid(&mut self) -> IOResultOr<Option<i64>> {
        let Some(result) = self.search_result.front() else {
            return Err(LimboError::InternalError(
                "search_result must not be empty when query_rowid is called".to_string(),
            )
            .into());
        };
        Ok(IOResult::Done(Some(result.0)))
    }

    fn query_column(&mut self, _: usize) -> IOResultOr<Value> {
        let Some(result) = self.search_result.front() else {
            return Err(LimboError::InternalError(
                "search_result must not be empty when query_column is called".to_string(),
            )
            .into());
        };
        Ok(IOResult::Done(Value::from_f64(result.1)))
    }

    fn query_next(&mut self) -> IOResultOr<bool> {
        let _ = self.search_result.pop_front();
        Ok(IOResult::Done(!self.search_result.is_empty()))
    }

    fn estimate_cost(
        &self,
        context: &IndexMethodCostContext<'_>,
    ) -> Option<IndexMethodCostEstimate> {
        let base = context.base_table_rows.max(1.0);
        let literal_limit = context
            .arguments
            .get(1)
            .and_then(Self::constant_integer_expression);
        let candidates = match self.oversample {
            None => base,
            Some(factor) => match literal_limit {
                Some(limit) if limit > 0 => {
                    base.min((limit as f64) * (factor as f64)).max(limit as f64)
                }
                _ => base,
            },
        };
        let estimated_rows = match literal_limit {
            Some(0) => 0,
            Some(limit) if limit > 0 => (limit as u64).min(base as u64),
            _ => base as u64,
        };
        // Cost model (mirrors FTS shape): score the candidate rows
        // the method will actually visit, then materialize results.
        // Exact mode visits every row (cost ~ scan); approx mode
        // visits only the oversampled candidate set. Compared
        // against scan/seek access paths in joins; single-table use
        // is unconditional like FTS/toy.
        Some(IndexMethodCostEstimate {
            estimated_cost: candidates + estimated_rows as f64,
            estimated_rows,
        })
    }
}

impl VectorDenseIndexMethodCursor {
    fn constant_integer_expression(expr: &ast::Expr) -> Option<i64> {
        match expr {
            ast::Expr::Parenthesized(expressions) if expressions.len() == 1 => {
                Self::constant_integer_expression(&expressions[0])
            }
            _ => match crate::util::parse_signed_number(expr).ok()? {
                Value::Numeric(Numeric::Integer(value)) => Some(value),
                Value::Numeric(Numeric::Float(value)) => {
                    crate::util::cast_real_to_integer(f64::from(value)).ok()
                }
                Value::Null | Value::Text(_) | Value::Blob(_) => None,
            },
        }
    }
}
