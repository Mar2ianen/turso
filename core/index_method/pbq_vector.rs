//! PBQ vector index method (experimental, feature `pbq-index`).
//!
//! Attaches the transactional PBQ store (`crate::vector::pbq_tx`)
//! to a Float32Dense vector column. Query patterns mirror
//! `toy_vector_dense` (`vector_distance_{cos,l2,dot}(col, ?)`
//! ordered with LIMIT ?): candidates come from a pinned PBQ
//! generation snapshot scan (`oversample` x limit, default
//! 200x) plus any live staged rowids, then every candidate is
//! reranked with the exact scalar distance read from the
//! table, so reported distances and ordering are exact *over
//! the candidate set*. The method is approximate in general
//! and `EXPLAIN QUERY PLAN` discloses it via `(approx)`; with
//! the candidate set covering the table (small tables) results
//! are identical to `NOT INDEXED` scan+sort.
//!
//! Transaction mapping onto `TxPbqStore`:
//! - `insert`/`delete` stage into the store delta (after a
//!   resumable base-rows load from the table when reopening a
//!   persisted store; a generation whose rowid set disagrees
//!   with the table is rebuilt wholesale at load time — this
//!   heals crash divergence between DB and index commits).
//! - `stage_statement_commit` snapshots pre-statement state
//!   (generation + base rows + delta) onto the shared rollback
//!   stack and *prepares* the next generation file. Nothing is
//!   published yet: the manifest still points at the last
//!   committed generation, so other readers never see
//!   uncommitted index state.
//! - `on_transaction_committed` publishes the prepared
//!   generation (manifest flip) — the DB commit is the atomic
//!   point for table + index together. A crash before DB
//!   commit leaves the manifest at the old generation (the
//!   prepared file is an orphan cleaned at open); a crash
//!   between DB commit and publish is healed by the load-time
//!   rebuild check. This hook performs manifest IO although
//!   the trait prefers infallible hooks; failure no longer
//!   panics: the prepared generation stays pending, the next
//!   write retries the publish first (fail-closed error if IO
//!   still fails), reads keep serving the committed rows via
//!   the staged-delta overlay, and a restart heals via the
//!   load-time rebuild check. Only rollback-republish failure
//!   poisons the in-process store (fail-closed until reopen).
//! - `on_transaction_rolled_back` discards the prepared
//!   generation and restores pre-transaction state.
//! - `on_savepoint_rolled_back` discards the prepared
//!   generation, restores the delta to its pre-statement
//!   snapshot (ONE stack level), and re-prepares. Limitation:
//!   without a savepoint-creation hook the engine does not
//!   tell us how many levels a rollback spans; multi-statement
//!   savepoint rollbacks under-revert the index (the next
//!   load-rebuild check heals it). Single-statement
//!   savepoints are exact.
//! - `abort_statement` restores the delta snapshot taken at
//!   the statement's first write (prepared state from earlier
//!   statements in the transaction is untouched).
//!
//! Storage lives in a sibling directory `<dbpath>.pbq-<index>/`
//! (or a temp dir for
//! `:memory:`) guarded by an flock held by the store; a second
//! connection to the same DB fails to open the index rather
//! than corrupting it (single-writer slice limitation).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use crate::ast;
use crate::index_method::{
    parse_patterns, BackingSchema, IndexMethod, IndexMethodAttachment, IndexMethodConfiguration,
    IndexMethodContext, IndexMethodCursor, IndexMethodDefinition, IndexMethodMvccSupport,
    PBQ_VECTOR_INDEX_METHOD_NAME,
};
use crate::io_yield_one;
use crate::return_if_io;
use crate::storage::btree::CursorTrait;
use crate::sync::Arc;
use crate::types::{IOCompletions, IOResult, IOResultOr, ImmutableRecord, ValueRef};
use crate::vector::blockwise_store::{AsyncScan, StepOut};
use crate::vector::operations;
use crate::vector::pbq_tx::{Delta, PreparedCommit, TxError, TxPbqStore};
use crate::vector::vector_types::{Vector, VectorType};
use crate::{LimboError, Result, Value};

const DEFAULT_OVERSAMPLE: usize = 200;

fn tx_err(e: TxError) -> LimboError {
    LimboError::InternalError(format!("pbq_vector: {e}"))
}

fn parse_with_usize(
    configuration: &IndexMethodConfiguration,
    name: &str,
    default: usize,
) -> Result<usize> {
    match configuration.parameters.get(name) {
        None => Ok(default),
        Some(&Value::Numeric(crate::numeric::Numeric::Integer(v))) if v >= 0 => Ok(v as usize),
        Some(&Value::Numeric(crate::numeric::Numeric::Float(v))) if f64::from(v) >= 0.0 => {
            Ok(f64::from(v) as usize)
        }
        Some(_) => Err(LimboError::InvalidArgument(format!(
            "pbq_vector: WITH parameter {name} must be a non-negative integer"
        ))),
    }
}

#[derive(Debug)]
pub struct PbqVectorIndexMethod;

struct SavedState {
    gen: u64,
    base: BTreeMap<u64, Vec<f32>>,
    /// Delta as it was before the statement that pushed this
    /// entry (savepoint-rollback restore point).
    delta_before: Delta,
}

#[derive(Default)]
pub(crate) struct Shared {
    store: Mutex<Option<Arc<TxPbqStore>>>,
    stack: Mutex<Vec<SavedState>>,
    /// Generation prepared by `stage_statement_commit` but not
    /// yet published. Published (manifest flip) only from
    /// `on_transaction_committed`, so the DB commit is the
    /// atomic point for table + index together: a crash before
    /// DB commit leaves the manifest at the old generation
    /// (prepared file is an orphan cleaned at open), a crash
    /// after DB commit but before/during publish leaves the
    /// rowid-set rebuild check at next load to heal.
    prepared: Mutex<Option<PreparedCommit>>,
    /// Set when the commit-hook publish failed (IO). Cleared
    /// by a successful retry at the next write. While set,
    /// write paths retry the publish before staging new work
    /// and fail closed if IO still fails.
    publish_failed: Mutex<bool>,
    /// Irrecoverable in-process divergence (rollback
    /// republish IO failure): all entry points fail closed
    /// with this message until the store is reopened (the
    /// load-time rebuild check then heals from the table).
    poisoned: Mutex<Option<String>>,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared").finish_non_exhaustive()
    }
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn store_dir(
    configuration: &IndexMethodConfiguration,
    context: &IndexMethodContext,
) -> Result<PathBuf> {
    let conn = context.connection()?;
    let db = conn.get_source_database(context.database().id);
    let sanitized = sanitize(&configuration.index_name);
    let path = db.path.as_str();
    let memory_like = path.is_empty() || path == ":memory:" || path.starts_with("file::memory:");
    if memory_like {
        Ok(std::env::temp_dir().join(format!(
            "turso-pbq-{}-{}-{}",
            context.database().incarnation,
            context.index().runtime_id,
            sanitized
        )))
    } else {
        Ok(PathBuf::from(format!("{path}.pbq-{sanitized}")))
    }
}

fn resolve_store(
    shared: &Shared,
    configuration: &IndexMethodConfiguration,
    context: &IndexMethodContext,
    dims: Option<usize>,
) -> Result<Arc<TxPbqStore>> {
    let mut slot = shared.store.lock().unwrap();
    if let Some(s) = slot.as_ref() {
        return Ok(s.clone());
    }
    let dir = store_dir(configuration, context)?;
    let store = if dir.join("manifest").exists() {
        let dims = dims.unwrap_or_else(|| crate::vector::pbq_tx::manifest_dims(&dir).unwrap_or(1));
        TxPbqStore::open(&dir, dims).map_err(tx_err)?
    } else {
        TxPbqStore::create(&dir, dims.unwrap_or(1)).map_err(tx_err)?
    };
    let store = Arc::new(store);
    if let Ok(conn) = context.connection() {
        store.set_io(conn.db.io.clone());
    }
    *slot = Some(store.clone());
    Ok(store)
}

#[derive(Debug)]
pub struct PbqVectorIndexMethodAttachment {
    configuration: IndexMethodConfiguration,
    patterns: Vec<ast::Select>,
    oversample: usize,
    shared: Arc<Shared>,
}

impl IndexMethod for PbqVectorIndexMethod {
    fn attach(
        &self,
        dialect: &dyn crate::dialect::Dialect,
        configuration: &IndexMethodConfiguration,
    ) -> Result<Arc<dyn IndexMethodAttachment>> {
        let oversample = parse_with_usize(configuration, "oversample", DEFAULT_OVERSAMPLE)?;
        if oversample == 0 {
            return Err(LimboError::InvalidArgument(
                "pbq_vector: WITH parameter oversample must be positive".to_string(),
            ));
        }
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
        Ok(Arc::new(PbqVectorIndexMethodAttachment {
            configuration: configuration.clone(),
            patterns: parse_patterns(dialect, &refs)?,
            oversample,
            shared: Arc::new(Shared::default()),
        }))
    }
}

impl IndexMethodAttachment for PbqVectorIndexMethodAttachment {
    fn definition<'a>(&'a self) -> IndexMethodDefinition<'a> {
        IndexMethodDefinition {
            method_name: PBQ_VECTOR_INDEX_METHOD_NAME,
            table_name: &self.configuration.table_name,
            index_name: &self.configuration.index_name,
            patterns: self.patterns.as_slice(),
            backing_btree: false,
            results_materialized: true,
            mvcc_support: IndexMethodMvccSupport::ExternalTransactional,
        }
    }

    fn init(&self) -> Result<Box<dyn IndexMethodCursor>> {
        Ok(Box::new(PbqVectorIndexMethodCursor::new(
            self.configuration.clone(),
            self.shared.clone(),
            self.oversample,
        )))
    }

    fn backing_schema(&self) -> BackingSchema {
        BackingSchema::new(Vec::new(), Vec::new())
    }

    fn eqp_suffix(&self) -> &str {
        " (approx)"
    }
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

fn exact_distance(metric: Metric, stored: &Vector, query: &Vector) -> Result<f64> {
    match metric {
        Metric::Cos => operations::distance_cos::vector_distance_cos(stored, query),
        Metric::L2 => operations::distance_l2::vector_distance_l2(stored, query),
        Metric::Dot => operations::distance_dot::vector_distance_dot(stored, query),
    }
}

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

fn decode_insert_values(values: &[crate::vdbe::Register]) -> Result<(i64, Vec<f32>)> {
    let rowid = values
        .last()
        .and_then(|r| r.get_value().as_int())
        .ok_or_else(|| LimboError::InternalError("pbq_vector: missing rowid".to_string()))?;
    let blob = values
        .first()
        .and_then(|r| r.get_value().to_blob())
        .ok_or_else(|| LimboError::ConversionError("Invalid vector type".to_string()))?;
    let vector = Vector::from_slice_owned(blob)?;
    if !matches!(vector.vector_type, VectorType::Float32Dense) {
        return Err(LimboError::ConversionError(
            "Vectors must be of the same type".to_string(),
        ));
    }
    Ok((rowid, vector.as_f32_slice().to_vec()))
}

fn decode_delete_rowid(values: &[crate::vdbe::Register]) -> Result<i64> {
    values
        .last()
        .and_then(|r| r.get_value().as_int())
        .ok_or_else(|| LimboError::InternalError("pbq_vector: missing rowid".to_string()))
}

#[derive(Debug)]
enum PendingOp {
    Insert(u64, Vec<f32>),
    Delete(u64),
}

#[derive(Debug, Clone, PartialEq)]
enum LoadStep {
    Rewind,
    Read,
    Next,
    Finish,
}

#[derive(Debug, PartialEq)]
enum SearchStep {
    ScanRewind,
    ScanRead,
    ScanNext,
    Finish,
}

#[derive(Debug)]
struct Search {
    metric: Metric,
    query: Vector<'static>,
    limit: i64,
    step: SearchStep,
    scored: Vec<(f64, i64)>,
}

pub struct PbqVectorIndexMethodCursor {
    configuration: IndexMethodConfiguration,
    col_pos: usize,
    shared: Arc<Shared>,
    oversample: usize,
    store: Option<Arc<TxPbqStore>>,
    store_dir: Option<PathBuf>,
    main_btree: Option<Box<dyn CursorTrait>>,
    load_step: Option<LoadStep>,
    load_rows: Vec<(u64, Vec<f32>)>,
    pending_ops: Vec<PendingOp>,
    op_inflight: bool,
    stmt_delta_snapshot: Option<Delta>,
    candidate_set: HashSet<i64>,
    search_state: Option<Search>,
    /// In-flight non-blocking PBQ funnel scan (None when not
    /// scanning). Created from the pinned snapshot's store;
    /// yields completions to the executor instead of blocking.
    scan: Option<AsyncScan<'static>>,
    search_result: VecDeque<(i64, f64)>,
}

impl std::fmt::Debug for PbqVectorIndexMethodCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PbqVectorIndexMethodCursor")
            .field("table", &self.configuration.table_name)
            .field("index", &self.configuration.index_name)
            .finish_non_exhaustive()
    }
}

impl PbqVectorIndexMethodCursor {
    pub(crate) fn new(
        configuration: IndexMethodConfiguration,
        shared: Arc<Shared>,
        oversample: usize,
    ) -> Self {
        let col_pos = configuration.columns[0].pos_in_table;
        Self {
            configuration,
            col_pos,
            shared,
            oversample,
            store: None,
            store_dir: None,
            main_btree: None,
            load_step: None,
            load_rows: Vec::new(),
            pending_ops: Vec::new(),
            op_inflight: false,
            stmt_delta_snapshot: None,
            candidate_set: HashSet::new(),
            search_state: None,
            scan: None,
            search_result: VecDeque::new(),
        }
    }

    /// Resumable base-rows load (table scan) driving until done
    /// or an IO yield. On finish: loads base rows, rebuilds the
    /// generation if its rowid set disagrees with the table,
    /// then applies queued insert/delete ops.
    fn drive_load(&mut self) -> IOResultOr<()> {
        let store = self
            .store
            .clone()
            .expect("store resolved before drive_load");
        if store.has_base_rows() && self.load_step.is_none() {
            return Ok(IOResult::Done(()));
        }
        if self.load_step.is_none() {
            self.load_step = Some(LoadStep::Rewind);
            self.load_rows.clear();
        }
        loop {
            match self.load_step.clone().expect("load step") {
                LoadStep::Rewind => {
                    let main = self.main_btree.as_mut().ok_or_else(|| {
                        LimboError::InternalError("pbq_vector cursor not opened".to_string())
                    })?;
                    return_if_io!(main.rewind());
                    self.load_step = Some(LoadStep::Read);
                }
                LoadStep::Read => {
                    let has = self.main_btree.as_ref().expect("main cursor").has_record();
                    if !has {
                        self.load_step = Some(LoadStep::Finish);
                        continue;
                    }
                    let rowid = {
                        let main = self.main_btree.as_mut().expect("main cursor");
                        return_if_io!(main.rowid())
                    };
                    let Some(rowid) = rowid else {
                        return Err(LimboError::Corrupt(
                            "pbq_vector: row without rowid".to_string(),
                        )
                        .into());
                    };
                    let mut owned = None;
                    let dims = {
                        let main = self.main_btree.as_mut().expect("main cursor");
                        let record = return_if_io!(main.record());
                        let Some(record) = record else {
                            return Err(LimboError::Corrupt(
                                "pbq_vector: row missing during load scan".to_string(),
                            )
                            .into());
                        };
                        let vector = decode_dense_vector(record, self.col_pos, &mut owned)?;
                        self.load_rows
                            .push((rowid as u64, vector.as_f32_slice().to_vec()));
                        vector.dims
                    };
                    let _ = dims;
                    self.load_step = Some(LoadStep::Next);
                }
                LoadStep::Next => {
                    let main = self.main_btree.as_mut().expect("main cursor");
                    return_if_io!(main.next());
                    self.load_step = Some(LoadStep::Read);
                }
                LoadStep::Finish => {
                    let rows = std::mem::take(&mut self.load_rows);
                    store.load_base_rows(rows.clone()).map_err(tx_err)?;
                    // Rebuild check: generation rowids must equal
                    // table rowids, else DB/index commits diverged
                    // (crash between them) — heal by republishing
                    // a full generation from the table.
                    let snap_ids: HashSet<u64> = {
                        let snap = store.snapshot().map_err(tx_err)?;
                        if snap.rows() == 0 {
                            HashSet::new()
                        } else {
                            snap.scan_topk(&vec![0.0f32; snap.dims()], usize::MAX)
                                .map_err(tx_err)?
                                .into_iter()
                                .collect()
                        }
                    };
                    let base_ids: HashSet<u64> = rows.iter().map(|(id, _)| *id).collect();
                    if snap_ids != base_ids {
                        store.commit().map_err(tx_err)?;
                    }
                    for op in std::mem::take(&mut self.pending_ops) {
                        match op {
                            PendingOp::Insert(id, v) => {
                                // CREATE INDEX populate on a fresh
                                // store already has base loaded;
                                // post-load queued inserts are new
                                // rows unless the table scan saw them.
                                store.insert(id, v).map_err(tx_err)?;
                            }
                            PendingOp::Delete(id) => {
                                store.delete(id).map_err(tx_err)?;
                            }
                        }
                    }
                    self.op_inflight = false;
                    self.load_step = None;
                    return Ok(IOResult::Done(()));
                }
            }
        }
    }
}

impl IndexMethodCursor for PbqVectorIndexMethodCursor {
    fn create(&mut self, context: &IndexMethodContext) -> IOResultOr<()> {
        // Store creation is deferred to first insert (dims come
        // from the first vector). Just record the directory.
        self.store_dir = Some(store_dir(&self.configuration, context)?);
        Ok(IOResult::Done(()))
    }

    fn destroy(&mut self, context: &IndexMethodContext) -> IOResultOr<()> {
        let dir = match &self.store_dir {
            Some(d) => d.clone(),
            None => store_dir(&self.configuration, context)?,
        };
        {
            let mut slot = self.shared.store.lock().unwrap();
            *slot = None;
        }
        self.store = None;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(IOResult::Done(()))
    }

    fn open_read(&mut self, context: &IndexMethodContext) -> IOResultOr<()> {
        self.store_dir = Some(store_dir(&self.configuration, context)?);
        self.main_btree = Some(context.open_table_cursor(&self.configuration.table_name)?);
        self.store = Some(resolve_store(
            &self.shared,
            &self.configuration,
            context,
            None,
        )?);
        self.search_state = None;
        self.search_result.clear();
        Ok(IOResult::Done(()))
    }

    fn open_write(&mut self, context: &IndexMethodContext) -> IOResultOr<()> {
        self.store_dir = Some(store_dir(&self.configuration, context)?);
        self.main_btree = Some(context.open_table_cursor(&self.configuration.table_name)?);
        self.store = Some(resolve_store(
            &self.shared,
            &self.configuration,
            context,
            None,
        )?);
        Ok(IOResult::Done(()))
    }

    fn insert(&mut self, values: &[crate::vdbe::Register]) -> IOResultOr<()> {
        let (rowid, vector) = decode_insert_values(values)?;
        // Store must be resolved with context; insert has none.
        // Resolution happened at open_write/create time via
        // store_dir cache + shared slot from query/stage paths;
        // if not yet resolved, defer: queue the op and let the
        // next context-bearing hook (stage) resolve and load.
        let Some(store) = self.store.clone() else {
            self.pending_ops
                .push(PendingOp::Insert(rowid as u64, vector));
            self.op_inflight = true;
            return Ok(IOResult::Done(()));
        };
        if self.stmt_delta_snapshot.is_none() {
            self.stmt_delta_snapshot = Some(store.delta_snapshot());
        }
        self.check_poisoned().map_err(tx_err)?;
        if *self.shared.publish_failed.lock().unwrap() {
            self.retry_pending_publish().map_err(tx_err)?;
        }
        if !store.has_base_rows() || self.load_step.is_some() || !self.pending_ops.is_empty() {
            if !self.op_inflight {
                self.pending_ops
                    .push(PendingOp::Insert(rowid as u64, vector));
                self.op_inflight = true;
            }
            return self.drive_load();
        }
        store.insert(rowid as u64, vector).map_err(tx_err)?;
        Ok(IOResult::Done(()))
    }

    fn delete(&mut self, values: &[crate::vdbe::Register]) -> IOResultOr<()> {
        let rowid = decode_delete_rowid(values)?;
        let Some(store) = self.store.clone() else {
            self.pending_ops.push(PendingOp::Delete(rowid as u64));
            self.op_inflight = true;
            return Ok(IOResult::Done(()));
        };
        if self.stmt_delta_snapshot.is_none() {
            self.stmt_delta_snapshot = Some(store.delta_snapshot());
        }
        self.check_poisoned().map_err(tx_err)?;
        if *self.shared.publish_failed.lock().unwrap() {
            self.retry_pending_publish().map_err(tx_err)?;
        }
        if !store.has_base_rows() || self.load_step.is_some() || !self.pending_ops.is_empty() {
            if !self.op_inflight {
                self.pending_ops.push(PendingOp::Delete(rowid as u64));
                self.op_inflight = true;
            }
            return self.drive_load();
        }
        store.delete(rowid as u64).map_err(tx_err)?;
        Ok(IOResult::Done(()))
    }

    fn stage_statement_commit(&mut self, context: &IndexMethodContext) -> IOResultOr<()> {
        // Resolve store (dims from any staged vector, else the
        // committed generation's dims / placeholder 1 for a
        // fresh empty store, adopted on first insert).
        if self.store.is_none() {
            let dims = self.pending_ops.iter().find_map(|op| match op {
                PendingOp::Insert(_, v) => Some(v.len()),
                PendingOp::Delete(_) => None,
            });
            let store = resolve_store(&self.shared, &self.configuration, context, dims)?;
            self.store = Some(store);
        }
        if !self.store.as_ref().expect("resolved").has_base_rows() {
            return self.drive_load();
        }
        let store = self.store.clone().expect("resolved");
        self.check_poisoned().map_err(tx_err)?;
        // Publish retry is for write statements only: stage
        // also runs when a read cursor closes, and reads must
        // keep serving committed rows via the staged overlay
        // while a publish is pending. A writer is a cursor
        // that staged ops during this statement.
        let this_cursor_wrote =
            self.stmt_delta_snapshot.is_some() || self.op_inflight || !self.pending_ops.is_empty();
        if this_cursor_wrote && *self.shared.publish_failed.lock().unwrap() {
            self.retry_pending_publish().map_err(tx_err)?;
        }
        if store.has_staged() {
            // Record pre-statement state for savepoint/txn
            // rollback, then PREPARE the next generation only.
            // Publishing (manifest flip) is deferred to
            // on_transaction_committed so the DB commit is the
            // atomic point for table + index (see Shared doc).
            let delta_before = self
                .stmt_delta_snapshot
                .clone()
                .unwrap_or_else(|| store.delta_snapshot());
            let base = store
                .base_rows_snapshot()
                .expect("base loaded before stage");
            self.shared.stack.lock().unwrap().push(SavedState {
                gen: store.committed_gen(),
                base,
                delta_before,
            });
            let prepared = store.prepare().map_err(tx_err)?;
            *self.shared.prepared.lock().unwrap() = Some(prepared);
            self.stmt_delta_snapshot = None;
        }
        Ok(IOResult::Done(()))
    }

    fn abort_statement(&mut self, _context: &IndexMethodContext) {
        self.pending_ops.clear();
        self.op_inflight = false;
        self.load_step = None;
        if let (Some(store), Some(delta)) = (self.store.clone(), self.stmt_delta_snapshot.take()) {
            store.restore_delta(delta);
        }
    }

    fn on_statement_committed(&mut self, _context: &IndexMethodContext) {}

    fn on_transaction_committed(&mut self, _context: &IndexMethodContext) {
        // The DB transaction is durable: flip the manifest so
        // the prepared generation becomes visible atomically
        // with it. IO here violates the infallible-hook
        // preference (manifest write is the commit point for
        // the external store). Failure must not panic (the DB
        // already committed): keep the generation pending,
        // log, and let the next write retry fail-closed;
        // reads serve committed rows via the staged overlay
        // (publish clears the delta only on success), and a
        // restart heals via the load-time rebuild check.
        if let Err(e) = self.retry_pending_publish() {
            tracing::error!(
                "pbq_vector: deferred manifest publish failed (will retry on next write): {e}"
            );
        }
        self.shared.stack.lock().unwrap().clear();
        self.stmt_delta_snapshot = None;
    }

    fn on_transaction_rolled_back(&mut self, _context: &IndexMethodContext) {
        // Discard the unpublished prepared generation: its file
        // is an orphan the next open/GC cleans; the manifest
        // never moved, so readers still see the pre-txn gen.
        let _ = self.shared.prepared.lock().unwrap().take();
        let saved = {
            let mut stack = self.shared.stack.lock().unwrap();
            if stack.is_empty() {
                None
            } else {
                Some(stack.remove(0))
            }
        };
        self.shared.stack.lock().unwrap().clear();
        self.stmt_delta_snapshot = None;
        self.pending_ops.clear();
        self.op_inflight = false;
        if let (Some(store), Some(saved)) = (self.store.clone(), saved) {
            if let Err(e) = store.rollback_to_gen(saved.gen, saved.base) {
                // Manifest could not be restored while the DB
                // already rolled back: in-memory and on-disk
                // generations diverge. Fail closed in-process
                // (every entry point errors) until reopen,
                // where the load-time rebuild check heals.
                tracing::error!("pbq_vector: rollback republish failed, poisoning store: {e}");
                *self.shared.poisoned.lock().unwrap() =
                    Some(format!("pbq rollback republish failed: {e}"));
            }
        } else if let Some(store) = self.store.clone() {
            store.rollback();
        }
    }

    fn on_savepoint_rolled_back(&mut self, _context: &IndexMethodContext) {
        // Nothing was published yet in this model: discard the
        // prepared generation, restore the delta to its
        // pre-statement state (one stack level — see module
        // docs for the multi-statement limitation), and
        // re-prepare from the restored delta so a later commit
        // publishes exactly the surviving changes.
        let _ = self.shared.prepared.lock().unwrap().take();
        let saved = self.shared.stack.lock().unwrap().pop();
        self.stmt_delta_snapshot = None;
        if let (Some(store), Some(saved)) = (self.store.clone(), saved) {
            store.restore_delta(saved.delta_before);
            if store.has_staged() {
                match store.prepare() {
                    Ok(prepared) => {
                        *self.shared.prepared.lock().unwrap() = Some(prepared);
                    }
                    Err(e) => {
                        // No panic in hooks: the staged delta
                        // is restored and the next write
                        // statement re-prepares (stage path)
                        // or fails closed there; a restart
                        // heals via the rebuild check.
                        tracing::error!("pbq_vector: savepoint re-prepare failed (deferred): {e}");
                    }
                }
            }
        }
    }

    fn close(&mut self, _context: &IndexMethodContext) {
        self.main_btree = None;
        self.search_state = None;
        self.search_result.clear();
        self.load_step = None;
    }

    fn query_start(&mut self, values: &[crate::vdbe::Register]) -> IOResultOr<bool> {
        // Context is needed to resolve the store; query_start has
        // none in the trait signature — the store was resolved
        // at open_read/create time when possible, else resolve
        // lazily here from the cached store_dir + shared slot.
        let pattern_idx = values
            .first()
            .and_then(|r| r.get_value().as_int())
            .ok_or_else(|| {
                LimboError::InternalError("pbq_vector: missing pattern index".to_string())
            })? as usize;
        let Some(blob) = values.get(1).and_then(|r| r.get_value().to_blob()) else {
            return Err(LimboError::ConversionError("Invalid vector type".to_string()).into());
        };
        let limit = values
            .get(2)
            .and_then(|r| r.get_value().as_int())
            .ok_or_else(|| {
                LimboError::InternalError("pbq_vector: missing limit parameter".to_string())
            })?;
        let query = Vector::from_slice_owned(blob)?;
        if !matches!(query.vector_type, VectorType::Float32Dense) {
            return Err(LimboError::ConversionError(
                "Vectors must be of the same type".to_string(),
            )
            .into());
        }
        let query_f32 = query.as_f32_slice().to_vec();
        // Candidate generation needs a context for store
        // resolution; open_read cached it on the attachment
        // shared slot via resolve at open time when the store
        // already existed. If unresolved (fresh empty index),
        // there are no candidates.
        let mut candidates: Vec<i64> = Vec::new();
        let mut seen: HashSet<i64> = HashSet::new();
        if let Some(store) = self
            .store
            .clone()
            .or_else(|| self.shared.store.lock().unwrap().clone())
        {
            self.store = Some(store.clone());
            let cand_k = if limit < 0 {
                usize::MAX
            } else {
                (limit as usize)
                    .saturating_mul(self.oversample)
                    .max(limit as usize)
            };
            let snap = store.snapshot().map_err(tx_err)?;
            if self.scan.is_none() {
                if let Some(arc) = snap.store_arc() {
                    self.scan = Some(
                        AsyncScan::new_owned(arc, &query_f32, cand_k, None)
                            .map_err(|e| tx_err(TxError::Store(e)))?,
                    );
                }
            }
            let mut scan_done = self.scan.is_none();
            while let Some(scan) = self.scan.as_mut() {
                match scan.step().map_err(|e| tx_err(TxError::Store(e)))? {
                    StepOut::Yield(c) => {
                        io_yield_one!(c);
                    }
                    StepOut::Done(ids) => {
                        for id in ids {
                            let rid = id as i64;
                            if seen.insert(rid) {
                                candidates.push(rid);
                            }
                        }
                        self.scan = None;
                        scan_done = true;
                        break;
                    }
                }
            }
            debug_assert!(scan_done);
            for id in store.staged_live_rowids() {
                let rid = id as i64;
                if seen.insert(rid) {
                    candidates.push(rid);
                }
            }
        }
        self.candidate_set = candidates.iter().copied().collect();
        self.search_state = Some(Search {
            metric: Metric::from_pattern_idx(pattern_idx),
            query,
            limit,
            step: SearchStep::ScanRewind,
            scored: Vec::new(),
        });
        self.drive_search()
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
}

impl PbqVectorIndexMethodCursor {
    /// Retry publishing the pending prepared generation, if
    /// any. Ok when nothing is pending or the publish landed.
    /// On IO failure the prepared generation stays in the
    /// shared slot (publish borrows it and is idempotent per
    /// generation) and `publish_failed` is set.
    fn retry_pending_publish(&self) -> std::result::Result<(), TxError> {
        let Some(store) = self.store.clone() else {
            return Ok(());
        };
        let mut slot = self.shared.prepared.lock().unwrap();
        let Some(prepared) = slot.as_ref() else {
            *self.shared.publish_failed.lock().unwrap() = false;
            return Ok(());
        };
        match store.publish(prepared) {
            Ok(_) => {
                *slot = None;
                *self.shared.publish_failed.lock().unwrap() = false;
                Ok(())
            }
            Err(e) => {
                *self.shared.publish_failed.lock().unwrap() = true;
                Err(e)
            }
        }
    }

    fn check_poisoned(&self) -> std::result::Result<(), TxError> {
        if let Some(msg) = self.shared.poisoned.lock().unwrap().as_ref() {
            return Err(TxError::Io(std::io::Error::other(msg.clone())));
        }
        Ok(())
    }

    fn drive_search(&mut self) -> IOResultOr<bool> {
        loop {
            let Some(search) = self.search_state.as_mut() else {
                return Ok(IOResult::Done(!self.search_result.is_empty()));
            };
            match search.step {
                // Rerank by sequential scan over the candidate
                // set (not per-row seek): BTreeCursor seek after
                // a cold reopen was observed to miss existing
                // rows (cursor sees an empty/short btree), while
                // scans see the full table. IO yields resume by
                // step, and next()/record() retries are safe.
                SearchStep::ScanRewind => {
                    let main = self.main_btree.as_mut().ok_or_else(|| {
                        LimboError::InternalError("pbq_vector cursor not opened".to_string())
                    })?;
                    return_if_io!(main.rewind());
                    search.step = SearchStep::ScanRead;
                }
                SearchStep::ScanRead => {
                    let has = self.main_btree.as_ref().expect("main cursor").has_record();
                    if !has {
                        search.step = SearchStep::Finish;
                        continue;
                    }
                    let rowid = {
                        let main = self.main_btree.as_mut().expect("main cursor");
                        return_if_io!(main.rowid())
                    };
                    let Some(rowid) = rowid else {
                        search.step = SearchStep::ScanNext;
                        continue;
                    };
                    if !self.candidate_set.contains(&rowid) {
                        search.step = SearchStep::ScanNext;
                        continue;
                    }
                    let query = &search.query;
                    let metric = search.metric;
                    let mut owned = None;
                    let distance = {
                        let main = self.main_btree.as_mut().expect("main cursor");
                        let record = return_if_io!(main.record());
                        let Some(record) = record else {
                            search.step = SearchStep::ScanNext;
                            continue;
                        };
                        let vector = decode_dense_vector(record, self.col_pos, &mut owned)?;
                        if vector.dims != query.dims {
                            return Err(LimboError::ConversionError(
                                "Vectors must have the same dimensions".to_string(),
                            )
                            .into());
                        }
                        exact_distance(metric, &vector, query)?
                    };
                    search.scored.push((distance, rowid));
                    search.step = SearchStep::ScanNext;
                }
                SearchStep::ScanNext => {
                    let main = self.main_btree.as_mut().expect("main cursor");
                    return_if_io!(main.next());
                    search.step = SearchStep::ScanRead;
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
}
