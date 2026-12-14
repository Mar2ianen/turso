//! Transactional commit protocol for PBQ generations
//! (experimental slice, not yet SQL/index-method wired).
//!
//! Layout in one directory:
//! - `gen-<n>.pbqs`: immutable PBQ store generations (format
//!   from `blockwise_store`), written by the existing
//!   tmp+fsync+rename protocol: a generation file only ever
//!   appears complete.
//! - `manifest`: 32-byte commit record {magic, version, gen,
//!   crc32}, published by write-tmp + fsync + rename + dirsync.
//!   **The manifest rename is the commit point**: before it the
//!   previous generation is the visible state, after it the new
//!   one is. A crash anywhere else leaves either the old
//!   manifest (old generation visible, new generation file an
//!   orphan cleaned at recovery) or stray tmp files (ignored).
//!   The manifest is CRC-checked; a torn/corrupt manifest is a
//!   hard error at open (fail closed — atomic rename makes torn
//!   manifests impossible in-protocol, so a torn one means
//!   outside damage, never a guess).
//!
//! Transaction model (store layer; the future index-method
//! cursor maps statement/transaction hooks onto exactly this):
//! - Writes stage into an in-memory delta (insert/update =
//!   upsert of a vector, delete = tombstone) over the committed
//!   base rows. Rollback discards the delta; savepoints snapshot
//!   the delta; rollback-to restores it.
//! - `commit()` = prepare (merge base+delta, write generation
//!   file) then publish (manifest rename). The two phases are
//!   exposed separately (`prepare`/`publish`) so tests can
//!   crash between them.
//! - Snapshots pin their generation: `snapshot()` opens the
//!   committed generation file (the reader keeps seeing it even
//!   after later commits, via the open file) and registers a
//!   pin; GC never deletes a pinned generation file. Pins are
//!   in-process only — after a restart, `open` recovers the
//!   committed generation and cleans orphan generations.
//!
//! Base rows: the store never persists FP32 (that would be a
//! duplicate of the table). While a `TxPbqStore` is open it
//! holds the committed row map in memory (supplied at create,
//! or via `load_base_rows` after reopen — in the future index
//! method that comes from scanning the backing table). Reads
//! (`snapshot().scan_topk`) work from the generation file alone
//! after reopen, without base rows. A commit with a non-empty
//! delta after reopen requires `load_base_rows` first.

use crate::alloc::Vec;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use super::blockwise_store::{
    crc32, write_blockwise_with_ids, BlockwiseStore, StoreError, STORE_VERSION,
};

const MANIFEST_MAGIC: [u8; 8] = *b"PBQTX\0\0\0";
const MANIFEST_VERSION: u32 = 1;
const MANIFEST_LEN: usize = 32;
const TAIL_BITS: [u8; 3] = [4, 3, 3];

#[derive(Debug)]
pub enum TxError {
    Store(StoreError),
    Io(std::io::Error),
    CorruptManifest,
    DimensionMismatch,
    DuplicateRowid(u64),
    MissingRowid(u64),
    NoSavepoint,
    BaseRowsRequired,
}

impl std::fmt::Display for TxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(e) => write!(f, "pbq tx store: {e}"),
            Self::Io(e) => write!(f, "pbq tx io: {e}"),
            Self::CorruptManifest => write!(f, "pbq tx manifest corrupt"),
            Self::DimensionMismatch => write!(f, "pbq tx dimension mismatch"),
            Self::DuplicateRowid(id) => write!(f, "pbq tx duplicate rowid {id}"),
            Self::MissingRowid(id) => write!(f, "pbq tx missing rowid {id}"),
            Self::NoSavepoint => write!(f, "pbq tx no such savepoint"),
            Self::BaseRowsRequired => write!(f, "pbq tx base rows required before commit"),
        }
    }
}

impl From<StoreError> for TxError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<std::io::Error> for TxError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

pub type TxResult<T> = Result<T, TxError>;

/// Staged changes: rowid -> Some(vector) upsert, None tombstone.
pub type Delta = BTreeMap<u64, Option<Vec<f32>>>;

#[derive(Default)]
struct State {
    committed_gen: u64,
    /// Committed row map; `None` until supplied (after reopen).
    base_rows: Option<BTreeMap<u64, Vec<f32>>>,
    delta: Delta,
    savepoints: Vec<(String, Delta)>,
    /// Generation -> live snapshot count.
    pins: BTreeMap<u64, usize>,
}

struct Inner {
    dir: PathBuf,
    /// Mutable so an empty (gen 0) store can adopt the dims of
    /// its first inserted vector (placeholder dims are used when
    /// opening a not-yet-written store for reads).
    dims: Mutex<usize>,
    state: Mutex<State>,
    /// Held for the store's lifetime (unix flock on `<dir>/LOCK`):
    /// released by the OS on process death, so a crashed writer
    /// never leaves a stale lock. Non-unix: no locking (slice).
    #[allow(dead_code)]
    lock_file: Option<std::fs::File>,
    /// Optional async IO backend for snapshot reads
    /// (`open_async`); set once by the index-method resolver
    /// from the connection's IO. Unset: std-file snapshots
    /// (unit tests/benches use `open_async` directly).
    io: std::sync::OnceLock<Arc<dyn crate::io::IO>>,
}

#[cfg(unix)]
fn acquire_lock(dir: &Path) -> TxResult<Option<std::fs::File>> {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("LOCK"))?;
    // SAFETY: flock on our own fd.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(TxError::Store(StoreError::InvalidLayout(
            "pbq tx store locked by another connection",
        )));
    }
    Ok(Some(file))
}

#[cfg(not(unix))]
fn acquire_lock(_dir: &Path) -> TxResult<Option<std::fs::File>> {
    Ok(None)
}

/// Transactional PBQ generation store. See module docs.
pub struct TxPbqStore {
    inner: Arc<Inner>,
}

/// A prepared (generation written, manifest not yet published)
/// commit. Dropping it without `publish` is a crash/abort: the
/// generation file is an orphan the next open/GC cleans up.
pub struct PreparedCommit {
    gen: u64,
    merged_rows: BTreeMap<u64, Vec<f32>>,
}

fn gen_filename(gen: u64) -> String {
    format!("gen-{gen:020}.pbqs")
}

fn manifest_bytes(gen: u64) -> [u8; MANIFEST_LEN] {
    let mut buf = [0u8; MANIFEST_LEN];
    buf[0..8].copy_from_slice(&MANIFEST_MAGIC);
    buf[8..12].copy_from_slice(&MANIFEST_VERSION.to_le_bytes());
    buf[12..20].copy_from_slice(&gen.to_le_bytes());
    let crc = crc32(&buf[..28]);
    buf[28..32].copy_from_slice(&crc.to_le_bytes());
    buf
}

fn parse_manifest(data: &[u8]) -> TxResult<u64> {
    if data.len() != MANIFEST_LEN || data[0..8] != MANIFEST_MAGIC {
        return Err(TxError::CorruptManifest);
    }
    let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
    if version != MANIFEST_VERSION {
        return Err(TxError::CorruptManifest);
    }
    let stored = u32::from_le_bytes(data[28..32].try_into().unwrap());
    if stored != crc32(&data[..28]) {
        return Err(TxError::CorruptManifest);
    }
    Ok(u64::from_le_bytes(data[12..20].try_into().unwrap()))
}

/// Dims of the committed generation in `dir` (1 = placeholder
/// for gen 0/empty). Lets read-only openers resolve a store
/// without knowing the vector width up front.
pub fn manifest_dims(dir: &Path) -> TxResult<usize> {
    let data = std::fs::read(dir.join("manifest"))?;
    let gen = parse_manifest(&data)?;
    if gen == 0 {
        return Ok(1);
    }
    let path = dir.join(gen_filename(gen));
    if !path.exists() {
        return Ok(1);
    }
    Ok(BlockwiseStore::open(&path)?.dims())
}

fn fsync_dir(dir: &Path) -> TxResult<()> {
    let d = std::fs::File::open(dir)?;
    d.sync_all()?;
    Ok(())
}

fn write_manifest(dir: &Path, gen: u64) -> TxResult<()> {
    let tmp = dir.join(format!("manifest.tmp-{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        use std::io::Write;
        f.write_all(&manifest_bytes(gen))?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, dir.join("manifest"))?;
    fsync_dir(dir)
}

impl TxPbqStore {
    /// Create a fresh store directory (gen 0 = empty). Fails if
    /// a manifest already exists (use `open`).
    pub fn create(dir: &Path, dims: usize) -> TxResult<Self> {
        if dims == 0 {
            return Err(TxError::DimensionMismatch);
        }
        std::fs::create_dir_all(dir)?;
        if dir.join("manifest").exists() {
            return Err(TxError::Store(StoreError::InvalidLayout(
                "pbq tx store already exists",
            )));
        }
        let lock_file = acquire_lock(dir)?;
        write_manifest(dir, 0)?;
        Ok(Self {
            inner: Arc::new(Inner {
                dir: dir.to_path_buf(),
                dims: Mutex::new(dims),
                state: Mutex::new(State {
                    base_rows: Some(BTreeMap::new()),
                    ..State::default()
                }),
                lock_file,
                io: std::sync::OnceLock::new(),
            }),
        })
    }

    /// Recover an existing store: validate the manifest, clean
    /// orphan generations (files not referenced and not pinned —
    /// at open nothing is pinned) and stray manifest tmps, and
    /// expose the committed generation for snapshots. Base rows
    /// must be re-supplied via `load_base_rows` before writing.
    pub fn open(dir: &Path, dims: usize) -> TxResult<Self> {
        if dims == 0 {
            return Err(TxError::DimensionMismatch);
        }
        let manifest_path = dir.join("manifest");
        let data = std::fs::read(&manifest_path)?;
        let gen = parse_manifest(&data)?;
        let lock_file = acquire_lock(dir)?;
        let inner = Arc::new(Inner {
            dir: dir.to_path_buf(),
            dims: Mutex::new(dims),
            state: Mutex::new(State {
                committed_gen: gen,
                ..State::default()
            }),
            lock_file,
            io: std::sync::OnceLock::new(),
        });
        let store = Self { inner };
        store.gc()?;
        Ok(store)
    }

    /// Supply committed base rows (from the backing table scan
    /// in the future index method). Required after `open`
    /// before any commit with a staged delta.
    pub fn load_base_rows(&self, rows: Vec<(u64, Vec<f32>)>) -> TxResult<()> {
        let mut map = BTreeMap::new();
        for (id, v) in rows {
            if v.len() != self.dims() {
                return Err(TxError::DimensionMismatch);
            }
            if map.insert(id, v).is_some() {
                return Err(TxError::DuplicateRowid(id));
            }
        }
        self.inner.state.lock().unwrap().base_rows = Some(map);
        Ok(())
    }

    /// Live rowids in the staged delta (upserts only, no
    /// tombstones), for query-time candidate merging.
    pub fn staged_live_rowids(&self) -> Vec<u64> {
        let st = self.inner.state.lock().unwrap();
        st.delta
            .iter()
            .filter(|(_, v)| v.is_some())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Clone of committed base rows (None if not loaded).
    /// Used by the index-method adapter to snapshot pre-statement
    /// state for savepoint/transaction rollback republishing.
    pub fn base_rows_snapshot(&self) -> Option<BTreeMap<u64, Vec<f32>>> {
        self.inner.state.lock().unwrap().base_rows.clone()
    }

    /// Roll back the manifest to a previous generation (whose
    /// file must still exist — GC retains the tail), restore
    /// base rows, and clear the delta. Used by the index-method
    /// adapter when the engine rolls back a transaction or
    /// savepoint whose statements already published generations.
    pub fn rollback_to_gen(&self, gen: u64, base_rows: BTreeMap<u64, Vec<f32>>) -> TxResult<()> {
        if gen > 0 && !self.inner.dir.join(gen_filename(gen)).exists() {
            return Err(TxError::Store(StoreError::InvalidLayout(
                "pbq tx rollback generation file missing",
            )));
        }
        write_manifest(&self.inner.dir, gen)?;
        {
            let mut st = self.inner.state.lock().unwrap();
            st.committed_gen = gen;
            st.base_rows = Some(base_rows);
            st.delta.clear();
            st.savepoints.clear();
        }
        self.gc()?;
        Ok(())
    }

    pub fn has_base_rows(&self) -> bool {
        self.inner.state.lock().unwrap().base_rows.is_some()
    }

    pub fn has_staged(&self) -> bool {
        !self.inner.state.lock().unwrap().delta.is_empty()
    }

    /// Restore a previously captured delta (statement abort undo).
    pub fn restore_delta(&self, delta: Delta) {
        self.inner.state.lock().unwrap().delta = delta;
    }

    /// Snapshot of the current staged delta (statement abort undo).
    pub fn delta_snapshot(&self) -> Delta {
        self.inner.state.lock().unwrap().delta.clone()
    }

    pub fn committed_gen(&self) -> u64 {
        self.inner.state.lock().unwrap().committed_gen
    }

    fn live_in_delta_or_base(st: &State, rowid: u64) -> Option<bool> {
        if let Some(d) = st.delta.get(&rowid) {
            return Some(d.is_some());
        }
        st.base_rows.as_ref().map(|b| b.contains_key(&rowid))
    }

    pub fn dims(&self) -> usize {
        *self.inner.dims.lock().unwrap()
    }

    /// Adopt vector dims when the store is still empty (gen 0,
    /// no base rows, no delta): placeholder dims supplied at
    /// open-for-read are replaced by the first real vector.
    fn check_or_adopt_dims(&self, len: usize) -> TxResult<()> {
        if len == self.dims() {
            return Ok(());
        }
        let adopt = {
            let st = self.inner.state.lock().unwrap();
            st.committed_gen == 0
                && st.base_rows.as_ref().is_none_or(|b| b.is_empty())
                && st.delta.is_empty()
        };
        if adopt {
            *self.inner.dims.lock().unwrap() = len;
            Ok(())
        } else {
            Err(TxError::DimensionMismatch)
        }
    }

    pub fn insert(&self, rowid: u64, vector: Vec<f32>) -> TxResult<()> {
        self.check_or_adopt_dims(vector.len())?;
        if vector.iter().any(|v| !v.is_finite()) {
            return Err(TxError::Store(StoreError::NonFiniteInput));
        }
        let mut st = self.inner.state.lock().unwrap();
        if Self::live_in_delta_or_base(&st, rowid) == Some(true) {
            return Err(TxError::DuplicateRowid(rowid));
        }
        if st.base_rows.is_none() && st.committed_gen > 0 && !st.delta.contains_key(&rowid) {
            // Cannot prove absence without base rows after reopen.
            return Err(TxError::BaseRowsRequired);
        }
        st.delta.insert(rowid, Some(vector));
        Ok(())
    }

    pub fn update(&self, rowid: u64, vector: Vec<f32>) -> TxResult<()> {
        self.check_or_adopt_dims(vector.len())?;
        if vector.iter().any(|v| !v.is_finite()) {
            return Err(TxError::Store(StoreError::NonFiniteInput));
        }
        let mut st = self.inner.state.lock().unwrap();
        match Self::live_in_delta_or_base(&st, rowid) {
            Some(true) => {
                st.delta.insert(rowid, Some(vector));
                Ok(())
            }
            Some(false) => Err(TxError::MissingRowid(rowid)),
            None => Err(TxError::BaseRowsRequired),
        }
    }

    pub fn delete(&self, rowid: u64) -> TxResult<()> {
        let mut st = self.inner.state.lock().unwrap();
        match Self::live_in_delta_or_base(&st, rowid) {
            Some(true) => {
                st.delta.insert(rowid, None);
                Ok(())
            }
            Some(false) => Err(TxError::MissingRowid(rowid)),
            None => Err(TxError::BaseRowsRequired),
        }
    }

    pub fn savepoint(&self, name: &str) {
        let mut st = self.inner.state.lock().unwrap();
        // Re-using a name replaces the older savepoint (SQL
        // savepoint stacking: rollback_to finds the newest).
        let delta = st.delta.clone();
        st.savepoints.push((name.to_string(), delta));
    }

    pub fn rollback_to(&self, name: &str) -> TxResult<()> {
        let mut st = self.inner.state.lock().unwrap();
        let pos = st
            .savepoints
            .iter()
            .rposition(|(n, _)| n == name)
            .ok_or(TxError::NoSavepoint)?;
        st.delta = st.savepoints[pos].1.clone();
        st.savepoints.truncate(pos + 1);
        Ok(())
    }

    pub fn release(&self, name: &str) -> TxResult<()> {
        let mut st = self.inner.state.lock().unwrap();
        let pos = st
            .savepoints
            .iter()
            .rposition(|(n, _)| n == name)
            .ok_or(TxError::NoSavepoint)?;
        st.savepoints.truncate(pos);
        Ok(())
    }

    pub fn rollback(&self) {
        let mut st = self.inner.state.lock().unwrap();
        st.delta.clear();
        st.savepoints.clear();
    }

    /// Merge base + delta into the next generation file.
    /// Crash-safe: the generation appears only via the store's
    /// atomic rename; the manifest still points at the old gen.
    pub fn prepare(&self) -> TxResult<PreparedCommit> {
        let (gen, merged) = {
            let st = self.inner.state.lock().unwrap();
            let base = st.base_rows.as_ref().ok_or(TxError::BaseRowsRequired)?;
            let mut merged = base.clone();
            for (id, change) in &st.delta {
                match change {
                    Some(v) => {
                        merged.insert(*id, v.clone());
                    }
                    None => {
                        merged.remove(id);
                    }
                }
            }
            (st.committed_gen + 1, merged)
        };
        if !merged.is_empty() {
            let ids: Vec<u64> = merged.keys().copied().collect();
            let corpus: Vec<f32> = merged.values().flatten().copied().collect();
            let path = self.inner.dir.join(gen_filename(gen));
            write_blockwise_with_ids(&path, &corpus, self.dims(), TAIL_BITS, Some(&ids))?;
        }
        Ok(PreparedCommit {
            gen,
            merged_rows: merged,
        })
    }

    /// Publish a prepared generation: manifest rename (the
    /// commit point), then swap in-memory committed state and GC.
    /// Publish a prepared generation (manifest flip is the
    /// commit point). Borrows the prepared commit so callers
    /// can retry after an IO failure: manifest rewrite for
    /// the same generation is idempotent, and the in-memory
    /// state update is only reached after the manifest is
    /// durable. A gc() failure surfaces as Err even though
    /// the publish itself landed — retrying is still safe.
    pub fn publish(&self, prepared: &PreparedCommit) -> TxResult<u64> {
        let gen = prepared.gen;
        write_manifest(&self.inner.dir, gen)?;
        {
            let mut st = self.inner.state.lock().unwrap();
            st.committed_gen = gen;
            st.base_rows = Some(prepared.merged_rows.clone());
            st.delta.clear();
            st.savepoints.clear();
        }
        self.gc()?;
        Ok(gen)
    }

    /// prepare + publish.
    pub fn commit(&self) -> TxResult<u64> {
        let prepared = self.prepare()?;
        self.publish(&prepared)
    }

    /// Delete generation files that are neither committed nor
    /// pinned by a live snapshot, plus stray manifest tmps.
    /// Returns the number of generation files removed.
    pub fn gc(&self) -> TxResult<usize> {
        let (committed, pins) = {
            let st = self.inner.state.lock().unwrap();
            (
                st.committed_gen,
                st.pins.keys().copied().collect::<Vec<u64>>(),
            )
        };
        let mut removed = 0usize;
        for entry in std::fs::read_dir(&self.inner.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("manifest.tmp-") {
                let _ = std::fs::remove_file(entry.path());
                continue;
            }
            let Some(_gen) = parse_gen_filename(&name).filter(|g| {
                // Keep the previous generation too: rollback
                // republishes it (tail-2 retention).
                *g != committed && *g + 1 != committed && !pins.contains(g)
            }) else {
                continue;
            };
            if std::fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
        if removed > 0 {
            fsync_dir(&self.inner.dir)?;
        }
        Ok(removed)
    }

    /// Install the async IO backend used by future snapshots
    /// (first call wins; later calls are ignored).
    pub fn set_io(&self, io: Arc<dyn crate::io::IO>) {
        let _ = self.inner.io.set(io);
    }

    /// Pin the committed generation and return a reader for it.
    /// The snapshot keeps seeing its generation even after later
    /// commits (open file) and its file is GC-protected while alive.
    pub fn snapshot(&self) -> TxResult<Snapshot> {
        let gen = {
            let mut st = self.inner.state.lock().unwrap();
            let gen = st.committed_gen;
            *st.pins.entry(gen).or_insert(0) += 1;
            gen
        };
        // Empty generations (gen 0, or a commit whose merged rows
        // are empty) have no generation file by construction.
        let path = self.inner.dir.join(gen_filename(gen));
        let store = if gen == 0 || !path.exists() {
            None
        } else {
            let opened = match (self.inner.io.get(), path.to_str()) {
                (Some(io), Some(path_str)) => BlockwiseStore::open_async(io.clone(), path_str),
                _ => BlockwiseStore::open(&path),
            };
            match opened {
                Ok(s) => Some(Arc::new(s)),
                Err(e) => {
                    self.unregister(gen);
                    return Err(TxError::Store(e));
                }
            }
        };
        Ok(Snapshot {
            store,
            gen,
            inner: Arc::downgrade(&self.inner),
        })
    }

    fn unregister(&self, gen: u64) {
        let mut st = self.inner.state.lock().unwrap();
        if let Some(n) = st.pins.get_mut(&gen) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                st.pins.remove(&gen);
            }
        }
    }
}

fn parse_gen_filename(name: &str) -> Option<u64> {
    let num = name.strip_prefix("gen-")?.strip_suffix(".pbqs")?;
    num.parse().ok()
}

/// Pinned reader over one committed generation.
pub struct Snapshot {
    store: Option<Arc<BlockwiseStore>>,
    gen: u64,
    inner: Weak<Inner>,
}

impl Snapshot {
    pub fn generation(&self) -> u64 {
        self.gen
    }

    pub fn rows(&self) -> usize {
        self.store.as_ref().map(|s| s.rows()).unwrap_or(0)
    }

    pub fn dims(&self) -> usize {
        self.store.as_ref().map(|s| s.dims()).unwrap_or(0)
    }

    /// Shared handle for a non-blocking `AsyncScan` driven by
    /// the statement executor (index-method cursor).
    pub fn store_arc(&self) -> Option<Arc<BlockwiseStore>> {
        self.store.clone()
    }

    pub fn scan_topk(&self, query: &[f32], k: usize) -> TxResult<Vec<u64>> {
        match &self.store {
            None => Ok(Vec::new()),
            Some(s) => Ok(s.scan_topk(query, k)?),
        }
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            let mut st = inner.state.lock().unwrap();
            if let Some(n) = st.pins.get_mut(&self.gen) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    st.pins.remove(&self.gen);
                }
            }
        }
    }
}

/// Format version written by this build (re-exported for tests
/// and future index-method wiring that pins the layout).
pub const PBQ_TX_FORMAT_VERSION: u32 = STORE_VERSION;

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pbq-tx-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        dir
    }

    fn vec_at(seed: u32, dims: usize) -> Vec<f32> {
        (0..dims)
            .map(|i| (((seed * 131 + i as u32 * 17) % 100) as f32 - 50.0) / 25.0)
            .collect()
    }

    #[test]
    fn commit_visibility_and_snapshot_pinning() {
        let dir = tmp_dir("vis");
        let dims = 768usize;
        let tx = TxPbqStore::create(&dir, dims).unwrap();
        for id in 1..=20u64 {
            tx.insert(id, vec_at(id as u32, dims)).unwrap();
        }
        let gen1 = tx.commit().unwrap();
        assert_eq!(gen1, 1);
        let q = vec_at(3, dims);
        let snap1 = tx.snapshot().unwrap();
        let top1 = snap1.scan_topk(&q, 10).unwrap();
        assert_eq!(top1.len(), 10);
        assert_eq!(top1[0], 3, "query equals row 3");
        // Stage changes, rollback via savepoint, then commit an update.
        tx.delete(3).unwrap();
        tx.update(4, vec_at(4, dims)).unwrap();
        tx.savepoint("sp");
        tx.delete(4).unwrap();
        tx.rollback_to("sp").unwrap();
        // Uncommitted delta must not leak into snapshots.
        let snap_mid = tx.snapshot().unwrap();
        assert_eq!(snap_mid.generation(), 1);
        assert_eq!(snap_mid.scan_topk(&q, 10).unwrap(), top1);
        tx.commit().unwrap();
        let snap2 = tx.snapshot().unwrap();
        assert_eq!(snap2.generation(), 2);
        let top2 = snap2.scan_topk(&q, 10).unwrap();
        assert!(!top2.contains(&3), "deleted rowid gone after commit");
        // Pinned old snapshot still sees generation 1.
        assert_eq!(snap1.scan_topk(&q, 10).unwrap(), top1);
        drop(snap_mid);
        drop(snap1);
        drop(snap2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_and_validation() {
        let dir = tmp_dir("rb");
        let dims = 32usize;
        let tx = TxPbqStore::create(&dir, dims).unwrap();
        tx.insert(1, vec_at(1, dims)).unwrap();
        assert!(matches!(
            tx.insert(1, vec_at(2, dims)),
            Err(TxError::DuplicateRowid(1))
        ));
        assert!(matches!(
            tx.update(9, vec_at(9, dims)),
            Err(TxError::MissingRowid(9))
        ));
        assert!(matches!(tx.rollback_to("nope"), Err(TxError::NoSavepoint)));
        tx.commit().unwrap();
        tx.savepoint("a");
        tx.insert(2, vec_at(2, dims)).unwrap();
        tx.rollback();
        tx.commit().unwrap();
        let snap = tx.snapshot().unwrap();
        assert_eq!(snap.rows(), 1);
        drop(snap);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_between_prepare_and_publish_recovers_old_gen() {
        let dir = tmp_dir("crash");
        let dims = 32usize;
        let tx = TxPbqStore::create(&dir, dims).unwrap();
        tx.insert(1, vec_at(1, dims)).unwrap();
        tx.commit().unwrap();
        tx.insert(2, vec_at(2, dims)).unwrap();
        let prepared = tx.prepare().unwrap();
        assert_eq!(prepared.gen, 2);
        assert!(dir.join(gen_filename(2)).exists(), "gen file written");
        drop(prepared);
        drop(tx);
        // Simulate restart: manifest still points at gen 1; the
        // orphan gen-2 file must be cleaned by recovery.
        let tx2 = TxPbqStore::open(&dir, dims).unwrap();
        assert_eq!(tx2.committed_gen(), 1);
        assert!(!dir.join(gen_filename(2)).exists(), "orphan GC'd at open");
        let snap = tx2.snapshot().unwrap();
        assert_eq!(snap.rows(), 1);
        drop(snap);
        // Torn manifest fails closed.
        std::fs::write(dir.join("manifest"), b"PBQTX").unwrap();
        assert!(matches!(
            TxPbqStore::open(&dir, dims),
            Err(TxError::CorruptManifest)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Publish is retry-safe: an IO failure at manifest write
    /// (injected by blocking the manifest tmp path with a
    /// directory) leaves the prepared generation publishable,
    /// and retrying after clearing the obstacle lands the
    /// same generation exactly once (idempotent re-publish).
    #[cfg(unix)]
    #[test]
    fn publish_failure_is_retryable_and_idempotent() {
        let dir = tmp_dir("pubretry");
        let dims = 32usize;
        let tx = TxPbqStore::create(&dir, dims).unwrap();
        tx.insert(1, vec_at(1, dims)).unwrap();
        tx.commit().unwrap();
        tx.insert(2, vec_at(2, dims)).unwrap();
        let prepared = tx.prepare().unwrap();
        assert_eq!(prepared.gen, 2);
        let blocker = dir.join(format!("manifest.tmp-{}", std::process::id()));
        std::fs::create_dir(&blocker).unwrap();
        assert!(tx.publish(&prepared).is_err(), "manifest write blocked");
        assert_eq!(tx.committed_gen(), 1, "still on old generation");
        assert_eq!(tx.snapshot().unwrap().rows(), 1);
        // Clear obstacle: retry lands the same generation.
        std::fs::remove_dir(&blocker).unwrap();
        assert_eq!(tx.publish(&prepared).unwrap(), 2);
        assert_eq!(tx.snapshot().unwrap().rows(), 2);
        // Idempotent: publishing again is a no-op success.
        assert_eq!(tx.publish(&prepared).unwrap(), 2);
        assert_eq!(tx.snapshot().unwrap().rows(), 2);
        drop(tx);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn second_instance_fails_locked_until_first_drops() {
        // Multi-connection guard: a second live instance on the
        // same directory must fail to open (flock) rather than
        // corrupt the store; after the first drops, open works
        // and the committed generation is intact.
        let dir = tmp_dir("lock");
        let dims = 32usize;
        let tx1 = TxPbqStore::create(&dir, dims).unwrap();
        tx1.insert(1, vec_at(1, dims)).unwrap();
        tx1.commit().unwrap();
        match TxPbqStore::open(&dir, dims) {
            Err(TxError::Store(StoreError::InvalidLayout(m))) if m.contains("locked") => {}
            Err(e) => panic!("expected locked-store error, got: {e}"),
            Ok(_) => panic!("second instance must fail while first is live"),
        }
        drop(tx1);
        let tx2 = TxPbqStore::open(&dir, dims).unwrap();
        assert_eq!(tx2.committed_gen(), 1);
        assert_eq!(tx2.snapshot().unwrap().rows(), 1);
        drop(tx2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_respects_pinned_generations() {
        let dir = tmp_dir("gc");
        let dims = 32usize;
        let tx = TxPbqStore::create(&dir, dims).unwrap();
        tx.insert(1, vec_at(1, dims)).unwrap();
        tx.commit().unwrap();
        let snap1 = tx.snapshot().unwrap();
        tx.update(1, vec_at(7, dims)).unwrap();
        tx.commit().unwrap();
        // Gen1 file kept while snap1 pins it; gen2 is committed.
        assert!(dir.join(gen_filename(1)).exists());
        assert!(dir.join(gen_filename(2)).exists());
        drop(snap1);
        // Tail-2 retention: gen1 survives while committed is gen2
        // (rollback republish target); committing gen3 frees it.
        assert_eq!(tx.gc().unwrap(), 0);
        assert!(dir.join(gen_filename(1)).exists());
        tx.update(1, vec_at(8, dims)).unwrap();
        tx.commit().unwrap();
        // Publish already GC'd gen1 (tail-2 now keeps gen2+gen3);
        // an explicit gc is then a no-op.
        let _ = tx.gc().unwrap();
        assert!(!dir.join(gen_filename(1)).exists());
        assert!(dir.join(gen_filename(3)).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reopen_requires_base_rows_for_commit() {
        let dir = tmp_dir("reopen");
        let dims = 32usize;
        let tx = TxPbqStore::create(&dir, dims).unwrap();
        tx.insert(1, vec_at(1, dims)).unwrap();
        tx.commit().unwrap();
        drop(tx);
        let tx2 = TxPbqStore::open(&dir, dims).unwrap();
        // Reads work without base rows.
        let snap = tx2.snapshot().unwrap();
        assert_eq!(snap.rows(), 1);
        drop(snap);
        // Writes after reopen need base rows (table rescan).
        assert!(matches!(tx2.delete(1), Err(TxError::BaseRowsRequired)));
        tx2.load_base_rows(vec![(1, vec_at(1, dims))]).unwrap();
        tx2.delete(1).unwrap();
        tx2.commit().unwrap();
        assert_eq!(tx2.snapshot().unwrap().rows(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
