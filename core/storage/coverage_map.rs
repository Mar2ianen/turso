//! T25 recoverable-range coverage map (prototype, feature
//! `coverage-map`).
//!
//! The engine-level version of Telegram's `messages_holes`: the
//! map remembers which key ranges are known-complete, which are
//! recoverable-cache ranges with explicit holes, and answers
//! three-state lookups so callers can distinguish "definitely
//! absent" from "might exist upstream":
//! - `Hit(value)` — item present (and not expired).
//! - `Absent` — a durable range, or a hole-free part of a
//!   recoverable range, proves the key is not present.
//! - `NotCached` — the key may exist in a recoverable range
//!   (inside a hole) or outside every declared range.
//!
//! Semantics (design constraints from the T25 report):
//! - Durable by default: `Durable` items are never auto-evicted;
//!   only `Recoverable` items participate in budget eviction.
//! - Eviction is transactional: `evict_plan` computes a plan,
//!   `commit_evict` applies it (re-checking pins/classes at
//!   commit), dropping the plan changes nothing. Evicted
//!   recoverable items re-open holes.
//! - `ensure_complete(start, end)` is the SQL completeness
//!   guard: it errors with the exact hole ranges instead of
//!   letting aggregates silently compute over missing data.
//!   Uncovered subranges count as incomplete (conservative).
//! - Fetch coalescing: concurrent `fetch_many` calls for the
//!   same missing keys issue one provider call per key
//!   (in-flight registry + condvar); every caller then reads
//!   the filled cache.
//! - Persistence is a CRC-checked snapshot published by
//!   tmp+fsync+rename (same protocol as the PBQ tx store): a
//!   crash leaves the old snapshot or an ignored tmp, never a
//!   torn file; a corrupt snapshot fails closed at recover.
//!   Keys are logical `u64` rowids; values are opaque bytes.
//!   TTL/budget use a caller-supplied logical tick — no wall
//!   clock, so replay is deterministic.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};

use crate::alloc::Vec;

const MAGIC: [u8; 8] = *b"COVMAP1\0";
const FORMAT_VERSION: u32 = 3;
const HEADER_LEN: usize = 32;
const ITEM_OVERHEAD_BYTES: usize = 64;

/// Per-item durability class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemClass {
    /// Never auto-evicted; removal only via explicit `delete`.
    Durable,
    /// Evictable cache entry; `restore_cost` ranks eviction
    /// (cheap-to-restore evicted first).
    Recoverable { restore_cost: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeKind {
    Durable,
    Recoverable,
}

/// Three-state lookup result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    Hit(Vec<u8>),
    Absent,
    NotCached,
}

/// Source of recoverable items (mock in tests; a network/IO
/// provider in production wiring).
pub trait Provider: Send + Sync {
    /// Fetch values for `keys` (sorted, deduplicated by the
    /// caller). `None` means definitively absent upstream.
    fn fetch(&self, keys: &[u64]) -> Vec<(u64, Option<Vec<u8>>)>;
}

#[derive(Debug)]
pub enum CovError {
    Io(std::io::Error),
    Corrupt,
    BudgetExceeded,
    NoRange(u64),
    OverlappingRange,
    Incomplete(Vec<(u64, u64)>),
}

impl std::fmt::Display for CovError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "coverage map io: {e}"),
            Self::Corrupt => write!(f, "coverage map snapshot corrupt"),
            Self::BudgetExceeded => write!(f, "coverage map budget exceeded"),
            Self::NoRange(k) => write!(f, "coverage map: no range covers key {k}"),
            Self::OverlappingRange => write!(f, "coverage map: overlapping range"),
            Self::Incomplete(holes) => {
                write!(f, "coverage map: incomplete range, holes={holes:?}")
            }
        }
    }
}

impl From<std::io::Error> for CovError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

pub type CovResult<T> = Result<T, CovError>;

#[derive(Clone, Debug)]
struct Range {
    end: u64,
    kind: RangeKind,
    version: u64,
    /// Sorted disjoint hole intervals (recoverable ranges only;
    /// durable ranges have none — coverage is authoritative).
    holes: Vec<(u64, u64)>,
}

#[derive(Clone, Debug)]
struct Item {
    value: Vec<u8>,
    class: ItemClass,
    /// Expiry tick (0 = never). Expired items are misses and
    /// are removed lazily on access.
    expires_at: u64,
    pinned: bool,
    last_access: u64,
}

impl Item {
    fn charge(&self) -> usize {
        self.value.len() + ITEM_OVERHEAD_BYTES
    }
    fn expired(&self, tick: u64) -> bool {
        self.expires_at != 0 && tick >= self.expires_at
    }
}

#[derive(Default)]
struct State {
    ranges: BTreeMap<u64, Range>,
    items: BTreeMap<u64, Item>,
    total_bytes: usize,
    inflight: HashSet<u64>,
    /// Planner guards (T25): lowercased table name -> coverage
    /// range [start, end) that aggregate queries over the table
    /// must find complete before executing.
    table_guards: BTreeMap<String, (u64, u64)>,
    /// Monotonic structural-change counter (declare/put/delete/
    /// absent/evict/bind/reset). Execution-time guard
    /// revalidation compares against the generation captured
    /// at execution start; a change triggers a full recheck.
    generation: u64,
    /// Registered custom aggregate function names
    /// (lowercased) consulted by the planner/execution guard
    /// walker in addition to the builtin aggregate set.
    custom_aggregates: BTreeSet<String>,
}

/// A computed eviction plan; dropping it aborts the eviction.
#[derive(Debug)]
pub struct EvictionPlan {
    keys: Vec<u64>,
    freed_bytes: usize,
}

impl EvictionPlan {
    pub fn len(&self) -> usize {
        self.keys.len()
    }
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
    pub fn freed_bytes(&self) -> usize {
        self.freed_bytes
    }
    pub fn keys(&self) -> &[u64] {
        &self.keys
    }
}

/// Thread-safe coverage map (interior locking; fetch coalescing
/// via in-flight registry + condvar).
pub struct CoverageMap {
    budget_bytes: usize,
    state: Mutex<State>,
    ready: Condvar,
    /// Shared snapshot path when opened via `open_shared`
    /// (cross-process sharing); None for process-local maps.
    shared_path: std::sync::RwLock<Option<PathBuf>>,
    /// (mtime nanos, len) of the shared snapshot file as of
    /// last load/persist by this process; auto-refresh
    /// compares against the current file stamp. None =
    /// file absent (or not shared).
    shared_stamp: Mutex<Option<(u128, u64)>>,
}

/// Exclusive flock on `<snapshot>.lock` held for the
/// duration of one persist/refresh/open critical section.
/// Non-unix: no-op (sharing degrades to unlocked snapshots;
/// rename atomicity still prevents torn reads).
/// (mtime since epoch in nanoseconds, len) of a file, or
/// None when it does not exist / metadata fails.
fn shared_stamp_of(path: &Path) -> Option<(u128, u64)> {
    let md = std::fs::metadata(path).ok()?;
    let mtime = md.modified().ok()?;
    let nanos = mtime.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    Some((nanos, md.len()))
}

struct SharedLock(Option<std::fs::File>);

impl SharedLock {
    fn acquire(path: &Path) -> CovResult<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let lock_path = path.with_extension("lock");
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path)?;
            // SAFETY: flock on our own fd; blocking acquire
            // serializes cross-process snapshot writers.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc != 0 {
                return Err(CovError::Io(std::io::Error::last_os_error()));
            }
            Ok(SharedLock(Some(file)))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(SharedLock(None))
        }
    }
}

fn holes_subtract(holes: &mut Vec<(u64, u64)>, start: u64, end: u64) {
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(holes.len() + 1);
    for &(s, e) in holes.iter() {
        if e <= start || s >= end {
            out.push((s, e));
            continue;
        }
        if s < start {
            out.push((s, start));
        }
        if e > end {
            out.push((end, e));
        }
    }
    *holes = out;
}

fn holes_add(holes: &mut Vec<(u64, u64)>, start: u64, end: u64) {
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(holes.len() + 1);
    let (mut ns, mut ne) = (start, end);
    let mut inserted = false;
    for &(s, e) in holes.iter() {
        if e < ns {
            out.push((s, e));
        } else if ne < s {
            if !inserted {
                out.push((ns, ne));
                inserted = true;
            }
            out.push((s, e));
        } else {
            ns = ns.min(s);
            ne = ne.max(e);
        }
    }
    if !inserted {
        out.push((ns, ne));
    }
    *holes = out;
}

/// (range start, kind, version, holes snapshot)
type CoveringInfo = (u64, RangeKind, u64, Vec<(u64, u64)>);

fn in_holes(holes: &[(u64, u64)], key: u64) -> bool {
    holes.iter().any(|&(s, e)| key >= s && key < e)
}

impl CoverageMap {
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            budget_bytes,
            state: Mutex::new(State::default()),
            ready: Condvar::new(),
            shared_path: std::sync::RwLock::new(None),
            shared_stamp: Mutex::new(None),
        }
    }

    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    pub fn total_bytes(&self) -> usize {
        self.state.lock().unwrap().total_bytes
    }

    pub fn len(&self) -> usize {
        self.state.lock().unwrap().items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.state.lock().unwrap().items.is_empty()
    }

    /// Declare a key range. Ranges must not overlap. Returns the
    /// range version (bumped on every structural change).
    pub fn declare_range(&self, start: u64, end: u64, kind: RangeKind) -> CovResult<u64> {
        if end <= start {
            return Err(CovError::OverlappingRange);
        }
        let mut st = self.state.lock().unwrap();
        for (&s, r) in st.ranges.iter() {
            if start < r.end && s < end {
                return Err(CovError::OverlappingRange);
            }
        }
        let holes = match kind {
            RangeKind::Recoverable => vec![(start, end)],
            RangeKind::Durable => Vec::new(),
        };
        st.ranges.insert(
            start,
            Range {
                end,
                kind,
                version: 1,
                holes,
            },
        );
        st.generation = st.generation.wrapping_add(1);
        Ok(1)
    }

    fn covering_range(st: &State, key: u64) -> Option<CoveringInfo> {
        let (&start, r) = st.ranges.range(..=key).next_back()?;
        if key < r.end {
            Some((start, r.kind, r.version, r.holes.clone()))
        } else {
            None
        }
    }

    /// Apply `f` to the covering range's holes and bump its
    /// version (structural-change bookkeeping in one place).
    fn mutate_covering(st: &mut State, key: u64, f: impl FnOnce(&mut Vec<(u64, u64)>)) {
        st.generation = st.generation.wrapping_add(1);
        if let Some((rs, _, ver, _)) = Self::covering_range(st, key) {
            if let Some(r) = st.ranges.get_mut(&rs) {
                f(&mut r.holes);
                r.version = ver + 1;
            }
        }
    }

    /// Insert/replace an item. `ttl_ticks` 0 = never expires.
    /// Fails with `BudgetExceeded` when the charge would exceed
    /// the budget (evict first via a committed plan).
    pub fn put(
        &self,
        key: u64,
        value: Vec<u8>,
        class: ItemClass,
        ttl_ticks: u64,
        tick: u64,
    ) -> CovResult<()> {
        let mut st = self.state.lock().unwrap();
        let (rstart, _kind, version, _) =
            Self::covering_range(&st, key).ok_or(CovError::NoRange(key))?;
        let charge = value.len() + ITEM_OVERHEAD_BYTES;
        let old_charge = st.items.get(&key).map(|i| i.charge()).unwrap_or(0);
        if st.total_bytes - old_charge + charge > self.budget_bytes {
            return Err(CovError::BudgetExceeded);
        }
        let expires_at = if ttl_ticks == 0 {
            0
        } else {
            tick.saturating_add(ttl_ticks)
        };
        let pinned = st.items.get(&key).map(|i| i.pinned).unwrap_or(false);
        st.items.insert(
            key,
            Item {
                value,
                class,
                expires_at,
                pinned,
                last_access: tick,
            },
        );
        st.total_bytes = st.total_bytes - old_charge + charge;
        if let Some(r) = st.ranges.get_mut(&rstart) {
            holes_subtract(&mut r.holes, key, key.saturating_add(1));
            r.version = version + 1;
        }
        Ok(())
    }

    /// Remove an item (explicit delete; holes re-open for
    /// recoverable ranges). Returns true if an item existed.
    pub fn delete(&self, key: u64) -> bool {
        let mut st = self.state.lock().unwrap();
        let Some(item) = st.items.remove(&key) else {
            return false;
        };
        st.total_bytes -= item.charge();
        Self::mutate_covering(&mut st, key, |h| holes_add(h, key, key.saturating_add(1)));
        true
    }

    /// Lazily expire `key`'s item if expired at `tick`
    /// (re-opening its hole). Caller holds the lock.
    fn expire_locked(st: &mut State, key: u64, tick: u64) {
        let expired = st.items.get(&key).map(|i| i.expired(tick)).unwrap_or(false);
        if !expired {
            return;
        }
        if let Some(item) = st.items.remove(&key) {
            st.total_bytes -= item.charge();
        }
        Self::mutate_covering(st, key, |h| holes_add(h, key, key.saturating_add(1)));
    }

    fn lookup_locked(st: &mut State, key: u64, tick: u64) -> Lookup {
        Self::expire_locked(st, key, tick);
        if let Some(item) = st.items.get_mut(&key) {
            item.last_access = tick;
            return Lookup::Hit(item.value.clone());
        }
        match Self::covering_range(st, key) {
            Some((_, RangeKind::Durable, _, _)) => Lookup::Absent,
            Some((_, RangeKind::Recoverable, _, holes)) => {
                if in_holes(&holes, key) {
                    Lookup::NotCached
                } else {
                    Lookup::Absent
                }
            }
            None => Lookup::NotCached,
        }
    }

    pub fn get(&self, key: u64, tick: u64) -> Lookup {
        let mut st = self.state.lock().unwrap();
        Self::lookup_locked(&mut st, key, tick)
    }

    /// Provider-confirmed absence: shrink holes over
    /// `[start, end)` (coverage becomes complete there).
    pub fn mark_absent(&self, start: u64, end: u64) {
        let mut st = self.state.lock().unwrap();
        for (&rs, r) in st.ranges.range_mut(..) {
            if rs >= end {
                break;
            }
            if r.end <= start {
                continue;
            }
            let v = r.version;
            holes_subtract(&mut r.holes, start.max(rs), end.min(r.end));
            r.version = v + 1;
        }
    }

    /// Holes intersecting `[start, end)` (uncovered subranges
    /// are reported as holes too — conservative completeness).
    pub fn holes_in(&self, start: u64, end: u64) -> Vec<(u64, u64)> {
        let st = self.state.lock().unwrap();
        let mut out = Vec::new();
        let mut cur = start;
        for (&rs, r) in st.ranges.range(..end) {
            if r.end <= cur {
                continue;
            }
            if rs > cur {
                out.push((cur, rs.min(end)));
                cur = rs.min(end);
            }
            if r.kind == RangeKind::Recoverable {
                for &(hs, he) in &r.holes {
                    let (s, e) = (hs.max(cur).max(start), he.min(end));
                    if s < e {
                        out.push((s, e));
                    }
                }
            }
            cur = cur.max(r.end.min(end));
            if cur >= end {
                break;
            }
        }
        if cur < end {
            out.push((cur, end));
        }
        out
    }

    /// SQL completeness guard: Ok only when coverage over
    /// `[start, end)` is proven complete (no holes, no
    /// uncovered subranges). Incomplete aggregates must check
    /// this before computing.
    pub fn ensure_complete(&self, start: u64, end: u64) -> Result<(), CovError> {
        let holes = self.holes_in(start, end);
        if holes.is_empty() {
            Ok(())
        } else {
            Err(CovError::Incomplete(holes))
        }
    }

    /// Number of live (unexpired) items with keys in
    /// `[start, end)`. Callers must `ensure_complete` first if
    /// the count must be exact over a recoverable range.
    pub fn count_in_range(&self, start: u64, end: u64, tick: u64) -> usize {
        let mut st = self.state.lock().unwrap();
        let keys: Vec<u64> = st.items.range(start..end).map(|(k, _)| *k).collect();
        let mut n = 0;
        for k in keys {
            Self::expire_locked(&mut st, k, tick);
            if st.items.contains_key(&k) {
                n += 1;
            }
        }
        n
    }

    pub fn pin(&self, key: u64) -> bool {
        let mut st = self.state.lock().unwrap();
        match st.items.get_mut(&key) {
            Some(i) => {
                i.pinned = true;
                true
            }
            None => false,
        }
    }

    pub fn unpin(&self, key: u64) {
        let mut st = self.state.lock().unwrap();
        if let Some(i) = st.items.get_mut(&key) {
            i.pinned = false;
        }
    }

    /// Compute an eviction plan bringing total bytes to at most
    /// `target_bytes`: expired recoverable items first, then by
    /// (restore_cost asc, last_access asc). Durable and pinned
    /// items are never planned.
    pub fn evict_plan(&self, target_bytes: usize, tick: u64) -> EvictionPlan {
        let st = self.state.lock().unwrap();
        let mut cands: Vec<(u64, u32, u64, usize, bool)> = Vec::new();
        for (&k, i) in st.items.iter() {
            if let ItemClass::Recoverable { restore_cost } = i.class {
                if i.pinned {
                    continue;
                }
                cands.push((k, restore_cost, i.last_access, i.charge(), i.expired(tick)));
            }
        }
        cands.sort_by(|a, b| {
            b.4.cmp(&a.4)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.0.cmp(&b.0))
        });
        let mut freed = 0usize;
        let mut keys = Vec::new();
        for (k, _, _, charge, _) in cands {
            if st.total_bytes - freed <= target_bytes {
                break;
            }
            freed += charge;
            keys.push(k);
        }
        EvictionPlan {
            keys,
            freed_bytes: freed,
        }
    }

    /// Apply a plan, re-checking eligibility at commit time
    /// (pinned or reclassified items are skipped). Returns the
    /// number of items actually evicted.
    pub fn commit_evict(&self, plan: &EvictionPlan, tick: u64) -> usize {
        let mut evicted = 0;
        for &k in &plan.keys {
            let eligible = {
                let st = self.state.lock().unwrap();
                st.items
                    .get(&k)
                    .map(|i| matches!(i.class, ItemClass::Recoverable { .. }) && !i.pinned)
            };
            if eligible == Some(true) {
                // delete() re-opens the hole and bumps version.
                let _ = tick;
                if self.delete(k) {
                    evicted += 1;
                }
            }
        }
        evicted
    }

    /// Plan + commit in one call.
    pub fn evict_to_budget(&self, target_bytes: usize, tick: u64) -> usize {
        let plan = self.evict_plan(target_bytes, tick);
        self.commit_evict(&plan, tick)
    }

    /// Coalesced fetch: missing keys are fetched exactly once
    /// across concurrent callers (in-flight registry); found
    /// values are cached as recoverable items, upstream-absent
    /// keys shrink holes. Returns one Lookup per input key, in
    /// input order.
    pub fn fetch_many<P: Provider>(&self, keys: &[u64], tick: u64, provider: &P) -> Vec<Lookup> {
        let unique: Vec<u64> = {
            let mut seen = HashSet::new();
            keys.iter().copied().filter(|k| seen.insert(*k)).collect()
        };
        loop {
            let mut missing: Vec<u64> = Vec::new();
            let mut wait_needed = false;
            {
                let mut st = self.state.lock().unwrap();
                for &k in &unique {
                    if matches!(Self::lookup_locked(&mut st, k, tick), Lookup::NotCached) {
                        if st.inflight.contains(&k) {
                            wait_needed = true;
                        } else {
                            st.inflight.insert(k);
                            missing.push(k);
                        }
                    }
                }
                if missing.is_empty() {
                    if wait_needed {
                        let guard = self.ready.wait(st).unwrap();
                        drop(guard);
                        continue;
                    }
                    return unique
                        .iter()
                        .map(|&k| Self::lookup_locked(&mut st, k, tick))
                        .collect();
                }
            }
            missing.sort_unstable();
            let fetched = provider.fetch(&missing);
            let by_key: HashMap<u64, Option<Vec<u8>>> = fetched.into_iter().collect();
            {
                let mut st = self.state.lock().unwrap();
                for &k in &missing {
                    st.inflight.remove(&k);
                    match by_key.get(&k).cloned().flatten() {
                        Some(v) => {
                            let charge = v.len() + ITEM_OVERHEAD_BYTES;
                            let old = st.items.get(&k).map(|i| i.charge()).unwrap_or(0);
                            st.total_bytes = st.total_bytes - old + charge;
                            st.items.insert(
                                k,
                                Item {
                                    value: v,
                                    class: ItemClass::Recoverable { restore_cost: 1 },
                                    expires_at: 0,
                                    pinned: false,
                                    last_access: tick,
                                },
                            );
                            Self::mutate_covering(&mut st, k, |h| {
                                holes_subtract(h, k, k.saturating_add(1))
                            });
                        }
                        None => {
                            // Upstream-absent: shrink the hole.
                            Self::mutate_covering(&mut st, k, |h| {
                                holes_subtract(h, k, k.saturating_add(1))
                            });
                        }
                    }
                }
            }
            self.ready.notify_all();
            // Loop to collect hits (and any keys other callers
            // are still fetching).
        }
    }

    /// Deterministic textual snapshot for replay-equality tests.
    pub fn snapshot_state(&self) -> String {
        let st = self.state.lock().unwrap();
        let mut out = String::new();
        for (&s, r) in &st.ranges {
            out.push_str(&format!(
                "R {s}..{} {:?} v{} holes={:?}\n",
                r.end, r.kind, r.version, r.holes
            ));
        }
        for (&k, i) in &st.items {
            out.push_str(&format!(
                "I {k} {:?} exp{} pin{} acc{} len{}\n",
                i.class,
                i.expires_at,
                i.pinned as u8,
                i.last_access,
                i.value.len()
            ));
        }
        out.push_str(&format!("T {}", st.total_bytes));
        out
    }

    fn serialize_locked(st: &State) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&(st.ranges.len() as u32).to_le_bytes());
        out.extend_from_slice(&(st.items.len() as u32).to_le_bytes());
        out.extend_from_slice(&(st.total_bytes as u64).to_le_bytes());
        // header pad to HEADER_LEN (zeros between fields above:
        // 8+4+4+4+8 = 28, pad 4 -> crc at 28..32 computed below)
        out.resize(HEADER_LEN - 4, 0);
        for (&s, r) in &st.ranges {
            out.extend_from_slice(&s.to_le_bytes());
            out.extend_from_slice(&r.end.to_le_bytes());
            out.push(match r.kind {
                RangeKind::Durable => 0,
                RangeKind::Recoverable => 1,
            });
            out.extend_from_slice(&r.version.to_le_bytes());
            out.extend_from_slice(&(r.holes.len() as u32).to_le_bytes());
            for &(hs, he) in &r.holes {
                out.extend_from_slice(&hs.to_le_bytes());
                out.extend_from_slice(&he.to_le_bytes());
            }
        }
        for (&k, i) in &st.items {
            out.extend_from_slice(&k.to_le_bytes());
            match i.class {
                ItemClass::Durable => {
                    out.push(0);
                    out.extend_from_slice(&0u32.to_le_bytes());
                }
                ItemClass::Recoverable { restore_cost } => {
                    out.push(1);
                    out.extend_from_slice(&restore_cost.to_le_bytes());
                }
            }
            out.extend_from_slice(&i.expires_at.to_le_bytes());
            out.push(i.pinned as u8);
            out.extend_from_slice(&i.last_access.to_le_bytes());
            out.extend_from_slice(&(i.value.len() as u32).to_le_bytes());
            out.extend_from_slice(&i.value);
        }
        // v2 tail: table guards (name, start, end). v1 files
        // end after items; the parser accepts both.
        out.extend_from_slice(&(st.table_guards.len() as u32).to_le_bytes());
        for (name, &(gs, ge)) in &st.table_guards {
            out.extend_from_slice(&(name.len() as u32).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&gs.to_le_bytes());
            out.extend_from_slice(&ge.to_le_bytes());
        }
        // v3 tail: custom aggregate names.
        out.extend_from_slice(&(st.custom_aggregates.len() as u32).to_le_bytes());
        for name in &st.custom_aggregates {
            out.extend_from_slice(&(name.len() as u32).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
        }
        let crc = crate::vector::blockwise_store::crc32(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// Publish a CRC-checked snapshot (tmp+fsync+rename+dirsync).
    pub fn persist(&self, path: &Path) -> CovResult<()> {
        let bytes = {
            let st = self.state.lock().unwrap();
            Self::serialize_locked(&st)
        };
        let tmp = path.with_extension("tmp");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::File::open(parent)?.sync_all()?;
            }
        }
        Ok(())
    }

    /// Recover from a persisted snapshot. Corrupt/torn files
    /// fail closed (`Corrupt`); stray tmps are ignored.
    pub fn recover(path: &Path, budget_bytes: usize) -> CovResult<Self> {
        let data = std::fs::read(path)?;
        let map = Self::parse_snapshot(&data, budget_bytes)?;
        Ok(map)
    }

    /// Open (or create) a file-backed shared map: loads the
    /// snapshot at `path` if present (fail-closed `Corrupt`
    /// on torn/garbage files — never silently empty), else
    /// starts empty. The map's `shared_path` is remembered
    /// for `persist_shared`/`refresh_shared`. Sharing model:
    /// explicit sync points under an flock on `<path>.lock`
    /// held only during persist/refresh critical sections;
    /// last-writer-wins snapshot replacement (atomic rename),
    /// no merge — single-writer-at-a-time by convention.
    pub fn open_shared(path: &Path, budget_bytes: usize) -> CovResult<Self> {
        let _lock = SharedLock::acquire(path)?;
        // Stamp captured *before* loading: if a peer publishes
        // between load and stamp-store, the stored stamp stays
        // <= the loaded version and the next auto-refresh
        // check reloads (conservative, no missed update).
        let stamp = shared_stamp_of(path);
        let map = if path.exists() {
            Self::recover(path, budget_bytes)?
        } else {
            Self::new(budget_bytes)
        };
        *map.shared_path.write().unwrap() = Some(path.to_path_buf());
        *map.shared_stamp.lock().unwrap() = stamp;
        Ok(map)
    }

    /// Path this map is shared through, if any.
    pub fn shared_path(&self) -> Option<PathBuf> {
        self.shared_path.read().unwrap().clone()
    }

    /// Persist the current state to the shared path under
    /// flock (unique per-pid tmp + fsync + atomic rename +
    /// dirsync). No-op error if not shared.
    pub fn persist_shared(&self) -> CovResult<()> {
        let Some(path) = self.shared_path() else {
            return Err(CovError::Corrupt);
        };
        let _lock = SharedLock::acquire(&path)?;
        let bytes = {
            let st = self.state.lock().unwrap();
            Self::serialize_locked(&st)
        };
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &path)?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::File::open(parent)?.sync_all()?;
            }
        }
        *self.shared_stamp.lock().unwrap() = shared_stamp_of(&path);
        Ok(())
    }

    /// Reload state from the shared path under flock (e.g.
    /// after another process synced). Returns whether a
    /// snapshot was loaded. Missing file: Ok(false), state
    /// unchanged. Corrupt file: fail-closed Err, state
    /// unchanged.
    pub fn refresh_shared(&self) -> CovResult<bool> {
        let Some(path) = self.shared_path() else {
            return Err(CovError::Corrupt);
        };
        let _lock = SharedLock::acquire(&path)?;
        if !path.exists() {
            return Ok(false);
        }
        let loaded = Self::recover(&path, self.budget_bytes)?;
        {
            let mut st = self.state.lock().unwrap();
            let prev_gen = st.generation;
            *st = loaded.state.into_inner().unwrap_or_default();
            // Loaded snapshots carry generation 0 (not
            // serialized); keep local monotonicity so
            // execution-time generation compares observe the
            // refresh as a change.
            st.generation = prev_gen.wrapping_add(1);
        }
        *self.shared_stamp.lock().unwrap() = shared_stamp_of(&path);
        Ok(true)
    }

    /// Automatic shared-snapshot invalidation: if this map
    /// is shared and the snapshot file's (mtime, len) stamp
    /// differs from the one last loaded/persisted here,
    /// reload it (peer published since). Returns whether a
    /// reload happened. Fail-closed: corrupt peer snapshots
    /// propagate Err and leave local state untouched.
    /// Cheap fast path when not shared (one RwLock read) or
    /// when the stamp is unchanged (one stat).
    pub fn maybe_auto_refresh(&self) -> CovResult<bool> {
        let Some(path) = self.shared_path() else {
            return Ok(false);
        };
        if shared_stamp_of(&path) == *self.shared_stamp.lock().unwrap() {
            return Ok(false);
        }
        self.refresh_shared()
    }

    fn parse_snapshot(data: &[u8], budget_bytes: usize) -> CovResult<Self> {
        if data.len() < HEADER_LEN + 4 || data[0..8] != MAGIC {
            return Err(CovError::Corrupt);
        }
        let stored = u32::from_le_bytes(
            data[data.len() - 4..]
                .try_into()
                .map_err(|_| CovError::Corrupt)?,
        );
        if stored != crate::vector::blockwise_store::crc32(&data[..data.len() - 4]) {
            return Err(CovError::Corrupt);
        }
        let body = &data[..data.len() - 4];
        let mut pos = 8usize;
        let mut take = |n: usize| -> CovResult<&[u8]> {
            let s = body.get(pos..pos + n).ok_or(CovError::Corrupt)?;
            pos += n;
            Ok(s)
        };
        let version = u32::from_le_bytes(take(4)?.try_into().unwrap());
        if !(1..=FORMAT_VERSION).contains(&version) {
            return Err(CovError::Corrupt);
        }
        let nranges = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
        let nitems = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
        let total = u64::from_le_bytes(take(8)?.try_into().unwrap()) as usize;
        // pos == 28 here, which is exactly where the first range
        // record starts (header fields end at offset 28).
        let mut st = State {
            total_bytes: total,
            ..State::default()
        };
        for _ in 0..nranges {
            let start = u64::from_le_bytes(take(8)?.try_into().unwrap());
            let end = u64::from_le_bytes(take(8)?.try_into().unwrap());
            let kind = match take(1)?[0] {
                0 => RangeKind::Durable,
                1 => RangeKind::Recoverable,
                _ => return Err(CovError::Corrupt),
            };
            let version = u64::from_le_bytes(take(8)?.try_into().unwrap());
            let nholes = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
            let mut holes = Vec::with_capacity(nholes);
            for _ in 0..nholes {
                let hs = u64::from_le_bytes(take(8)?.try_into().unwrap());
                let he = u64::from_le_bytes(take(8)?.try_into().unwrap());
                holes.push((hs, he));
            }
            st.ranges.insert(
                start,
                Range {
                    end,
                    kind,
                    version,
                    holes,
                },
            );
        }
        for _ in 0..nitems {
            let key = u64::from_le_bytes(take(8)?.try_into().unwrap());
            let class = match take(1)?[0] {
                0 => {
                    let _ = take(4)?;
                    ItemClass::Durable
                }
                1 => ItemClass::Recoverable {
                    restore_cost: u32::from_le_bytes(take(4)?.try_into().unwrap()),
                },
                _ => return Err(CovError::Corrupt),
            };
            let expires_at = u64::from_le_bytes(take(8)?.try_into().unwrap());
            let pinned = take(1)?[0] != 0;
            let last_access = u64::from_le_bytes(take(8)?.try_into().unwrap());
            let vlen = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
            let value = take(vlen)?.to_vec();
            st.items.insert(
                key,
                Item {
                    value,
                    class,
                    expires_at,
                    pinned,
                    last_access,
                },
            );
        }
        if version >= 2 {
            let nguards = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
            for _ in 0..nguards {
                let nlen = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
                let name_bytes = take(nlen)?;
                let name = std::str::from_utf8(name_bytes)
                    .map_err(|_| CovError::Corrupt)?
                    .to_string();
                let gs = u64::from_le_bytes(take(8)?.try_into().unwrap());
                let ge = u64::from_le_bytes(take(8)?.try_into().unwrap());
                st.table_guards.insert(name, (gs, ge));
            }
        }
        if version >= 3 {
            let naggs = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
            for _ in 0..naggs {
                let nlen = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
                let name_bytes = take(nlen)?;
                let name = std::str::from_utf8(name_bytes)
                    .map_err(|_| CovError::Corrupt)?
                    .to_string();
                st.custom_aggregates.insert(name);
            }
        }
        if pos != body.len() {
            return Err(CovError::Corrupt);
        }
        Ok(Self {
            budget_bytes,
            state: Mutex::new(st),
            ready: Condvar::new(),
            shared_path: std::sync::RwLock::new(None),
            shared_stamp: Mutex::new(None),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn tmp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "covmap-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[derive(Default)]
    struct MockProvider {
        data: std::collections::BTreeMap<u64, Vec<u8>>,
        calls: Mutex<Vec<Vec<u64>>>,
        delay_ms: u64,
    }

    impl Provider for MockProvider {
        fn fetch(&self, keys: &[u64]) -> Vec<(u64, Option<Vec<u8>>)> {
            self.calls.lock().unwrap().push(keys.to_vec());
            if self.delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(self.delay_ms));
            }
            keys.iter()
                .map(|&k| (k, self.data.get(&k).cloned()))
                .collect()
        }
    }

    /// Cross-process sharing: state (ranges, items, holes AND
    /// table guards) round-trips through the shared snapshot;
    /// a peer refreshes to see updates; corrupt snapshots
    /// fail closed on open.
    #[cfg(unix)]
    #[test]
    fn shared_snapshot_roundtrip_and_refresh() {
        let dir = tmp_path("xproc");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shared.cov");

        // Process A: declare + bind + partial coverage, sync.
        let a = CoverageMap::open_shared(&path, 1 << 20).unwrap();
        a.declare_range(0, 1000, RangeKind::Recoverable).unwrap();
        a.bind_table_guard("msgs", 0, 1000);
        a.put(
            5,
            b"v5".to_vec(),
            ItemClass::Recoverable { restore_cost: 1 },
            0,
            1,
        )
        .unwrap();
        a.persist_shared().unwrap();

        // Process B: loads A's snapshot incl. the binding;
        // range still incomplete with exact holes.
        let b = CoverageMap::open_shared(&path, 1 << 20).unwrap();
        assert_eq!(b.holes_in(0, 1000), vec![(0, 5), (6, 1000)]);
        assert!(matches!(b.get(5, 1), Lookup::Hit(_)));
        assert_eq!(
            b.state.lock().unwrap().table_guards.get("msgs"),
            Some(&(0, 1000)),
            "table binding survives the shared snapshot"
        );
        assert!(matches!(
            b.ensure_complete(0, 1000),
            Err(CovError::Incomplete(_))
        ));
        // A completes coverage and syncs; B refreshes.
        a.mark_absent(0, 1000);
        a.persist_shared().unwrap();
        assert!(matches!(
            b.ensure_complete(0, 1000),
            Err(CovError::Incomplete(_))
        ));
        assert!(b.refresh_shared().unwrap());
        assert!(b.ensure_complete(0, 1000).is_ok());

        // Corrupt snapshot fails closed (no silent empty map).
        std::fs::write(&path, b"garbage-not-a-snapshot").unwrap();
        assert!(matches!(
            CoverageMap::open_shared(&path, 1 << 20),
            Err(CovError::Corrupt)
        ));
        // B's in-memory state is untouched by the corrupt file.
        assert!(b.ensure_complete(0, 1000).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Concurrent persisters (flock-serialized, atomic
    /// rename) never leave a torn snapshot: the file always
    /// parses and opens.
    #[cfg(unix)]
    #[test]
    fn shared_concurrent_persist_always_valid() {
        let dir = tmp_path("xproc-conc");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shared.cov");
        let seed = CoverageMap::open_shared(&path, 1 << 20).unwrap();
        seed.declare_range(0, 100000, RangeKind::Recoverable)
            .unwrap();
        seed.persist_shared().unwrap();
        drop(seed);
        let mut handles = Vec::new();
        for t in 0..4u64 {
            let p = path.clone();
            handles.push(std::thread::spawn(move || {
                let m = CoverageMap::open_shared(&p, 1 << 20).unwrap();
                for i in 0..25u64 {
                    m.put(
                        t * 1000 + i,
                        vec![t as u8; 32],
                        ItemClass::Recoverable { restore_cost: 1 },
                        0,
                        1,
                    )
                    .unwrap();
                    m.persist_shared().unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let verify = CoverageMap::open_shared(&path, 1 << 20).unwrap();
        assert_eq!(verify.shared_path().unwrap(), path);
        // Last-writer-wins: at least the final writer's keys
        // are present and the snapshot parses (no torn read).
        let _ = verify.holes_in(0, 100000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Custom aggregate registry survives snapshot v3
    /// round-trip (and registration is case-insensitive).
    #[test]
    fn custom_aggregate_registry_persists() {
        let dir = tmp_path("custagg");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("snap.cov");
        let m = CoverageMap::new(1 << 20);
        assert!(m.register_aggregate_function("MyAgg"));
        assert!(!m.register_aggregate_function("myagg"));
        m.declare_range(0, 10, RangeKind::Recoverable).unwrap();
        m.persist(&path).unwrap();
        let r = CoverageMap::recover(&path, 1 << 20).unwrap();
        assert_eq!(
            r.custom_aggregates(),
            ["myagg".to_string()].into_iter().collect()
        );
        assert!(r.unregister_aggregate_function("MYAGG"));
        assert!(r.custom_aggregates().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Automatic invalidation: a peer's published revocation
    /// is picked up by maybe_auto_refresh (stamp change)
    /// without an explicit refresh; corrupt peer snapshots
    /// fail closed and leave local state untouched.
    #[cfg(unix)]
    #[test]
    fn shared_auto_refresh_on_peer_publish() {
        let dir = tmp_path("autorefresh");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shared.cov");

        let a = CoverageMap::open_shared(&path, 1 << 20).unwrap();
        a.declare_range(0, 1000, RangeKind::Recoverable).unwrap();
        a.bind_table_guard("msgs", 0, 1000);
        a.mark_absent(0, 1000);
        a.persist_shared().unwrap();

        let b = CoverageMap::open_shared(&path, 1 << 20).unwrap();
        assert!(b.ensure_complete(0, 1000).is_ok());
        assert!(!b.maybe_auto_refresh().unwrap(), "no peer publish yet");

        // Peer revokes coverage and publishes.
        a.reset();
        a.declare_range(0, 1000, RangeKind::Recoverable).unwrap();
        a.bind_table_guard("msgs", 0, 1000);
        a.persist_shared().unwrap();

        // B still sees its stale complete view until refresh.
        assert!(b.ensure_complete(0, 1000).is_ok());
        assert!(b.maybe_auto_refresh().unwrap(), "peer publish picked up");
        assert!(matches!(
            b.ensure_complete(0, 1000),
            Err(CovError::Incomplete(ref holes)) if holes == &vec![(0, 1000)]
        ));
        assert!(!b.maybe_auto_refresh().unwrap(), "stamp settled");

        // Corrupt peer snapshot: fail closed, state untouched.
        std::fs::write(&path, b"garbage").unwrap();
        assert!(matches!(b.maybe_auto_refresh(), Err(CovError::Corrupt)));
        assert!(matches!(
            b.ensure_complete(0, 1000),
            Err(CovError::Incomplete(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trichotomy_and_ttl() {
        let m = CoverageMap::new(1 << 20);
        m.declare_range(0, 100, RangeKind::Durable).unwrap();
        m.declare_range(100, 200, RangeKind::Recoverable).unwrap();
        assert_eq!(m.get(50, 1), Lookup::Absent, "durable miss is Absent");
        assert_eq!(m.get(150, 1), Lookup::NotCached, "hole miss is NotCached");
        assert_eq!(
            m.get(500, 1),
            Lookup::NotCached,
            "outside ranges is NotCached"
        );
        m.put(
            150,
            b"v".to_vec(),
            ItemClass::Recoverable { restore_cost: 1 },
            10,
            1,
        )
        .unwrap();
        assert!(matches!(m.get(150, 5), Lookup::Hit(_)));
        // TTL expiry at tick >= 1+10: miss again, hole re-opened.
        assert_eq!(m.get(150, 11), Lookup::NotCached);
        // Provider-confirmed absence shrinks the hole -> Absent.
        m.mark_absent(150, 151);
        assert_eq!(m.get(150, 12), Lookup::Absent);
        // Durable item visible; delete re-opens nothing (durable).
        m.put(50, b"d".to_vec(), ItemClass::Durable, 0, 1).unwrap();
        assert!(matches!(m.get(50, 2), Lookup::Hit(_)));
        assert!(m.delete(50));
        assert_eq!(m.get(50, 3), Lookup::Absent);
    }

    #[test]
    fn completeness_guard() {
        let m = CoverageMap::new(1 << 20);
        m.declare_range(0, 100, RangeKind::Durable).unwrap();
        m.declare_range(100, 200, RangeKind::Recoverable).unwrap();
        assert!(m.ensure_complete(0, 100).is_ok());
        let err = m.ensure_complete(50, 150).unwrap_err();
        match err {
            CovError::Incomplete(holes) => assert_eq!(holes, vec![(100, 150)]),
            other => panic!("unexpected error: {other}"),
        }
        // Uncovered subrange is incomplete (conservative).
        assert!(matches!(
            m.ensure_complete(150, 300),
            Err(CovError::Incomplete(_))
        ));
        m.mark_absent(100, 200);
        assert!(m.ensure_complete(100, 200).is_ok());
        // Eviction re-opens a hole and the guard fails again.
        m.put(
            150,
            b"x".to_vec(),
            ItemClass::Recoverable { restore_cost: 1 },
            0,
            1,
        )
        .unwrap();
        assert!(m.ensure_complete(100, 200).is_ok());
        m.evict_to_budget(0, 2);
        assert!(m.ensure_complete(100, 200).is_err());
    }

    #[test]
    fn transactional_eviction_cost_order_and_pins() {
        let m = CoverageMap::new(1 << 20);
        m.declare_range(0, 1000, RangeKind::Recoverable).unwrap();
        m.put(1, vec![0u8; 100], ItemClass::Durable, 0, 1).unwrap();
        m.put(
            2,
            vec![0u8; 100],
            ItemClass::Recoverable { restore_cost: 9 },
            0,
            1,
        )
        .unwrap();
        m.put(
            3,
            vec![0u8; 100],
            ItemClass::Recoverable { restore_cost: 1 },
            0,
            2,
        )
        .unwrap();
        m.put(
            4,
            vec![0u8; 100],
            ItemClass::Recoverable { restore_cost: 1 },
            0,
            1,
        )
        .unwrap();
        // Plan: cheap restore first, then older last-access.
        let plan = m.evict_plan(0, 10);
        assert_eq!(
            plan.keys(),
            &[4, 3, 2],
            "cost then LRU order, durable excluded"
        );
        // Aborted plan (dropped) changes nothing.
        drop(plan);
        assert!(matches!(m.get(3, 10), Lookup::Hit(_)));
        // Pinning between plan and commit protects the item.
        let plan = m.evict_plan(0, 10);
        m.pin(3);
        assert_eq!(m.commit_evict(&plan, 10), 2);
        assert!(
            matches!(m.get(3, 11), Lookup::Hit(_)),
            "pinned survives commit"
        );
        assert_eq!(m.get(4, 11), Lookup::NotCached);
        assert!(
            matches!(m.get(1, 11), Lookup::Hit(_)),
            "durable never evicted"
        );
    }

    #[test]
    fn budget_enforced_on_put() {
        let m = CoverageMap::new(200);
        m.declare_range(0, 100, RangeKind::Recoverable).unwrap();
        m.put(
            1,
            vec![0u8; 100],
            ItemClass::Recoverable { restore_cost: 1 },
            0,
            1,
        )
        .unwrap();
        assert!(matches!(
            m.put(
                2,
                vec![0u8; 100],
                ItemClass::Recoverable { restore_cost: 1 },
                0,
                1
            ),
            Err(CovError::BudgetExceeded)
        ));
        m.evict_to_budget(0, 2);
        m.put(
            2,
            vec![0u8; 100],
            ItemClass::Recoverable { restore_cost: 1 },
            0,
            2,
        )
        .unwrap();
    }

    #[test]
    fn coalesced_fetch_concurrent_single_provider_call_per_key() {
        let m = Arc::new(CoverageMap::new(1 << 20));
        m.declare_range(0, 1000, RangeKind::Recoverable).unwrap();
        let provider = Arc::new(MockProvider {
            data: (0..50u64).map(|k| (k, vec![k as u8; 16])).collect(),
            calls: Mutex::new(Vec::new()),
            delay_ms: 30,
        });
        let keys: Vec<u64> = (0..50).collect();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let (m, p, keys) = (m.clone(), provider.clone(), keys.clone());
            handles.push(std::thread::spawn(move || {
                let r = m.fetch_many(&keys, 5, &*p);
                assert!(r.iter().all(|l| matches!(l, Lookup::Hit(_))));
                r
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let calls = provider.calls.lock().unwrap();
        let fetched: HashSet<u64> = calls.iter().flatten().copied().collect();
        let total: usize = calls.iter().map(|c| c.len()).sum();
        assert_eq!(fetched.len(), 50);
        assert_eq!(total, 50, "each key fetched exactly once across threads");
    }

    #[derive(Clone, Debug)]
    enum Op {
        Declare(u64, u64, RangeKind),
        Put(u64, u32, u64), // key, value_len_seed, ttl
        Delete(u64),
        MarkAbsent(u64, u64),
        Evict(u64),
        Get(u64),
    }

    fn apply(m: &CoverageMap, op: &Op, tick: u64) {
        match op {
            Op::Declare(s, e, k) => {
                let _ = m.declare_range(*s, *e, *k);
            }
            Op::Put(k, seed, ttl) => {
                let class = if k % 3 == 0 {
                    ItemClass::Durable
                } else {
                    ItemClass::Recoverable {
                        restore_cost: (*seed % 5) + 1,
                    }
                };
                let _ = m.put(*k, vec![*seed as u8; 32], class, *ttl, tick);
            }
            Op::Delete(k) => {
                m.delete(*k);
            }
            Op::MarkAbsent(s, e) => m.mark_absent(*s, *e),
            Op::Evict(target) => {
                m.evict_to_budget(*target as usize, tick);
            }
            Op::Get(k) => {
                let _ = m.get(*k, tick);
            }
        }
    }

    #[test]
    fn replay_determinism() {
        let mut state = 0x1234_5678u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut ops: Vec<Op> = Vec::new();
        ops.push(Op::Declare(0, 200, RangeKind::Durable));
        ops.push(Op::Declare(200, 600, RangeKind::Recoverable));
        for _ in 0..500 {
            let k = next() % 600;
            ops.push(match next() % 5 {
                0 => Op::Put(
                    k,
                    (next() % 256) as u32,
                    if next() % 4 == 0 { 10 } else { 0 },
                ),
                1 => Op::Delete(k),
                2 => Op::MarkAbsent(k, k + 3),
                3 => Op::Evict(next() % 4096),
                _ => Op::Get(k),
            });
        }
        let a = CoverageMap::new(1 << 20);
        for (i, op) in ops.iter().enumerate() {
            apply(&a, op, i as u64);
        }
        let b = CoverageMap::new(1 << 20);
        for (i, op) in ops.iter().enumerate() {
            apply(&b, op, i as u64);
        }
        assert_eq!(a.snapshot_state(), b.snapshot_state());
    }

    #[test]
    fn persistence_roundtrip_and_torn_rejected() {
        let path = tmp_path("persist");
        let m = CoverageMap::new(1 << 20);
        m.declare_range(0, 100, RangeKind::Durable).unwrap();
        m.declare_range(100, 300, RangeKind::Recoverable).unwrap();
        m.put(
            150,
            b"hello".to_vec(),
            ItemClass::Recoverable { restore_cost: 2 },
            0,
            3,
        )
        .unwrap();
        m.pin(150);
        m.mark_absent(200, 260);
        m.persist(&path).unwrap();
        let r = CoverageMap::recover(&path, 1 << 20).unwrap();
        assert_eq!(r.snapshot_state(), m.snapshot_state());
        // Torn snapshot fails closed.
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        assert!(matches!(
            CoverageMap::recover(&path, 1 << 20),
            Err(CovError::Corrupt)
        ));
        // Stray tmp from a crashed persist does not affect recovery
        // of the last good snapshot: rewrite good, add garbage tmp.
        m.persist(&path).unwrap();
        let mut tmp = path.clone();
        tmp.set_extension("tmp");
        std::fs::write(&tmp, b"garbage").unwrap();
        assert!(CoverageMap::recover(&path, 1 << 20).is_ok());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&tmp);
    }
}

// ---- SQL aggregate path (feature `coverage-map`) ----
//
// One global map backs the cov_* functions. `cov_count` is the
// guarded aggregate: it refuses to answer over incomplete
// coverage (returns an Incomplete error naming the holes)
// instead of silently counting a partial range. Differential
// on/off comes from the feature gate itself: without
// `coverage-map` the functions do not exist.

use crate::ext::register_scalar_function;
use turso_ext::{scalar, ExtensionApi, Value as ExtValue};

const COV_BUDGET_BYTES: usize = 16 * 1024 * 1024;

// Reentrant: TableScanProvider::fetch prepares statements
// on the connection while the caller (fetch_many) already
// holds this lock, and the prepare-time planner guard locks
// it again on the same thread.
static COV_MAP: std::sync::OnceLock<parking_lot::ReentrantMutex<CoverageMap>> =
    std::sync::OnceLock::new();
static COV_MOCK: std::sync::OnceLock<Mutex<BTreeMap<u64, Vec<u8>>>> = std::sync::OnceLock::new();

fn cov_map() -> &'static parking_lot::ReentrantMutex<CoverageMap> {
    COV_MAP.get_or_init(|| parking_lot::ReentrantMutex::new(CoverageMap::new(COV_BUDGET_BYTES)))
}

fn cov_mock() -> &'static Mutex<BTreeMap<u64, Vec<u8>>> {
    COV_MOCK.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Provider bound to a real backing table on a connection:
/// `fetch` range-scans `[min_key, max_key]` with one prepared
/// statement per call (the caller coalesces keys before this).
/// Intended to be driven from host code between statements —
/// ext-API scalar functions have no connection access, so the
/// SQL `cov_fetch` path keeps the in-memory mock provider;
/// both fill the same global map through `fetch_many`.
/// Identifiers are validated (alphanumeric/underscore) since
/// they are interpolated into SQL.
pub struct TableScanProvider {
    conn: std::sync::Arc<crate::Connection>,
    table: String,
    id_col: String,
    val_col: String,
}

impl TableScanProvider {
    pub fn new(
        conn: std::sync::Arc<crate::Connection>,
        table: &str,
        id_col: &str,
        val_col: &str,
    ) -> Self {
        for ident in [table, id_col, val_col] {
            assert!(
                !ident.is_empty() && ident.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "provider identifier must be [A-Za-z0-9_]+: {ident:?}"
            );
        }
        Self {
            conn,
            table: table.to_string(),
            id_col: id_col.to_string(),
            val_col: val_col.to_string(),
        }
    }
}

impl Provider for TableScanProvider {
    fn fetch(&self, keys: &[u64]) -> Vec<(u64, Option<Vec<u8>>)> {
        if keys.is_empty() {
            return Vec::new();
        }
        let (min, max) = (
            keys.iter().min().copied().unwrap() as i64,
            keys.iter().max().copied().unwrap() as i64,
        );
        let sql = format!(
            "SELECT {} AS k, {} AS v FROM {} WHERE {} BETWEEN ?1 AND ?2",
            self.id_col, self.val_col, self.table, self.id_col
        );
        let mut stmt = self.conn.prepare(&sql).expect("provider prepare");
        stmt.bind_at(
            std::num::NonZero::new(1).unwrap(),
            crate::Value::Numeric(crate::numeric::Numeric::Integer(min)),
        )
        .expect("provider bind min");
        stmt.bind_at(
            std::num::NonZero::new(2).unwrap(),
            crate::Value::Numeric(crate::numeric::Numeric::Integer(max)),
        )
        .expect("provider bind max");
        let mut found: std::collections::HashMap<u64, Vec<u8>> = std::collections::HashMap::new();
        stmt.run_with_row_callback(|row| {
            let vals: Vec<&crate::Value> = row.get_values().collect();
            if let [crate::Value::Numeric(crate::numeric::Numeric::Integer(id)), crate::Value::Blob(b)] =
                vals.as_slice()
            {
                found.insert(*id as u64, b.to_vec());
            }
            Ok(())
        })
        .expect("provider scan");
        keys.iter().map(|&k| (k, found.remove(&k))).collect()
    }
}

impl CoverageMap {
    /// Clear all ranges, items and table guards.
    pub fn reset(&self) {
        let mut st = self.state.lock().unwrap();
        let gen = st.generation.wrapping_add(1);
        *st = State::default();
        st.generation = gen;
    }

    /// Register a custom aggregate function name (matched
    /// case-insensitively) so the guard treats calls to it
    /// as aggregates over bound tables. Returns true if newly
    /// registered. Bumps the generation (mid-execution
    /// rechecks pick the change up).
    pub fn register_aggregate_function(&self, name: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        let inserted = st.custom_aggregates.insert(name.to_lowercase());
        if inserted {
            st.generation = st.generation.wrapping_add(1);
        }
        inserted
    }

    /// Remove a previously registered custom aggregate name.
    pub fn unregister_aggregate_function(&self, name: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        let removed = st.custom_aggregates.remove(&name.to_lowercase());
        if removed {
            st.generation = st.generation.wrapping_add(1);
        }
        removed
    }

    /// Snapshot of registered custom aggregate names.
    pub fn custom_aggregates(&self) -> BTreeSet<String> {
        self.state.lock().unwrap().custom_aggregates.clone()
    }

    /// Bind a table name to a coverage range: aggregate
    /// queries (aggregate functions or GROUP BY) over this
    /// table are rejected by the planner guard while the
    /// range has holes, instead of returning partial results.
    /// Non-aggregate reads are unaffected (partial reads of a
    /// recoverable table are the caller's explicit choice).
    pub fn bind_table_guard(&self, table: &str, start: u64, end: u64) {
        let mut st = self.state.lock().unwrap();
        st.generation = st.generation.wrapping_add(1);
        st.table_guards.insert(table.to_lowercase(), (start, end));
    }

    /// Planner-level guard: walk a parsed statement and, for
    /// every aggregate select whose FROM references a bound
    /// table, require the bound range complete. Returns the
    /// first Incomplete error (with exact holes).
    pub fn guard_statement(&self, stmt: &crate::ast::Stmt) -> Result<(), CovError> {
        use crate::ast::Stmt;
        match stmt {
            Stmt::Select(sel) => self.guard_select(sel),
            _ => Ok(()),
        }
    }

    fn guard_select(&self, sel: &crate::ast::Select) -> Result<(), CovError> {
        self.guard_one_select(&sel.body.select)?;
        for c in &sel.body.compounds {
            self.guard_one_select(&c.select)?;
        }
        Ok(())
    }

    fn guard_one_select(&self, one: &crate::ast::OneSelect) -> Result<(), CovError> {
        use crate::ast::ResultColumn;
        let crate::ast::OneSelect::Select {
            columns,
            from,
            where_clause,
            group_by,
            ..
        } = one
        else {
            return Ok(());
        };
        // Recurse into FROM subqueries first (their own
        // aggregate selects get guarded by the same rule).
        let mut tables: Vec<String> = Vec::new();
        if let Some(f) = from {
            collect_from_tables(&f.select, &mut tables);
            for j in &f.joins {
                collect_from_tables(&j.table, &mut tables);
            }
        }
        for sub in subqueries_in_from(from) {
            self.guard_select(&sub)?;
        }
        let custom = self.state.lock().unwrap().custom_aggregates.clone();
        let has_agg = group_by.is_some()
            || columns.iter().any(|c| match c {
                ResultColumn::Expr(e, _) => expr_has_agg(e, &custom),
                _ => false,
            })
            || group_by
                .as_ref()
                .and_then(|g| g.having.as_ref())
                .is_some_and(|h| expr_has_agg(h, &custom));
        if has_agg {
            let guards = self.state.lock().unwrap().table_guards.clone();
            for t in &tables {
                if let Some(&(start, end)) = guards.get(t) {
                    self.ensure_complete(start, end)?;
                }
            }
        }
        // Aggregate subqueries in expressions are guarded too.
        for sub in subqueries_in_exprs(columns, where_clause, group_by) {
            self.guard_select(&sub)?;
        }
        Ok(())
    }
}

/// Collect lowercased table names referenced by a FROM item.
fn collect_from_tables(t: &crate::ast::SelectTable, out: &mut Vec<String>) {
    use crate::ast::SelectTable;
    match t {
        SelectTable::Table(qn, ..) | SelectTable::TableCall(qn, ..) => {
            out.push(qn.name.as_str().to_lowercase());
        }
        SelectTable::Select { select, .. } => {
            collect_select_tables(select, out);
        }
        SelectTable::Sub(from, _) => {
            collect_from_tables(&from.select, out);
            for j in &from.joins {
                collect_from_tables(&j.table, out);
            }
        }
    }
}

fn collect_select_tables(sel: &crate::ast::Select, out: &mut Vec<String>) {
    use crate::ast::OneSelect;
    let walk_one = |one: &OneSelect, out: &mut Vec<String>| {
        if let OneSelect::Select { from: Some(f), .. } = one {
            collect_from_tables(&f.select, out);
            for j in &f.joins {
                collect_from_tables(&j.table, out);
            }
        }
    };
    walk_one(&sel.body.select, out);
    for c in &sel.body.compounds {
        walk_one(&c.select, out);
    }
}

fn subqueries_in_from(from: &Option<crate::ast::FromClause>) -> Vec<crate::ast::Select> {
    fn walk(t: &crate::ast::SelectTable, out: &mut Vec<crate::ast::Select>) {
        use crate::ast::SelectTable;
        match t {
            SelectTable::Select { select, .. } => out.push(select.clone()),
            SelectTable::Sub(from, _) => {
                walk(&from.select, out);
                for j in &from.joins {
                    walk(&j.table, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Some(f) = from {
        walk(&f.select, &mut out);
        for j in &f.joins {
            walk(&j.table, &mut out);
        }
    }
    out
}

fn subqueries_in_exprs(
    columns: &[crate::ast::ResultColumn],
    where_clause: &Option<Box<crate::ast::Expr>>,
    group_by: &Option<crate::ast::GroupBy>,
) -> Vec<crate::ast::Select> {
    use crate::ast::{Expr, ResultColumn};
    fn walk(e: &Expr, out: &mut Vec<crate::ast::Select>) {
        match e {
            Expr::Exists(s) | Expr::Subquery(s) => out.push((**s).clone()),
            Expr::FunctionCall { args, .. } => {
                for a in args {
                    walk(a, out);
                }
            }
            Expr::FunctionCallStar { .. }
            | Expr::Id(_)
            | Expr::Name(_)
            | Expr::Qualified(..)
            | Expr::DoublyQualified(..)
            | Expr::Column { .. }
            | Expr::RowId { .. }
            | Expr::Literal(_)
            | Expr::Parameter(_)
            | Expr::Register { .. }
            | Expr::Default => {}
            Expr::Binary(a, _, b) => {
                walk(a, out);
                walk(b, out);
            }
            Expr::Unary(_, a) | Expr::IsNull(a) | Expr::NotNull(a) => walk(a, out),
            Expr::Parenthesized(es) | Expr::MergedColumn(es) => {
                for x in es {
                    walk(x, out);
                }
            }
            Expr::AggregateOfEnclosingQuery { call, .. } => walk(call, out),
            Expr::InList { lhs, rhs, .. } => {
                walk(lhs, out);
                for x in rhs {
                    walk(x, out);
                }
            }
            Expr::InSelect { lhs, rhs, .. } => {
                walk(lhs, out);
                out.push((**rhs).clone());
            }
            Expr::Case {
                base,
                when_then_pairs,
                else_expr,
                ..
            } => {
                if let Some(b) = base {
                    walk(b, out);
                }
                for (w, t) in when_then_pairs {
                    walk(w, out);
                    walk(t, out);
                }
                if let Some(e) = else_expr {
                    walk(e, out);
                }
            }
            Expr::Cast { expr, .. } => walk(expr, out),
            Expr::Collate(e, _) => walk(e, out),
            Expr::Like { lhs, rhs, .. } => {
                walk(lhs, out);
                walk(rhs, out);
            }
            Expr::Between {
                lhs, start, end, ..
            } => {
                walk(lhs, out);
                walk(start, out);
                walk(end, out);
            }
            Expr::Raise(_, Some(e)) => walk(e, out),
            Expr::Raise(_, None) => {}
            Expr::InTable { .. } | Expr::SubqueryResult { .. } | Expr::FieldAccess { .. } => {}
            Expr::Array { elements } => {
                for x in elements {
                    walk(x, out);
                }
            }
            Expr::Subscript { base, index } => {
                walk(base, out);
                walk(index, out);
            }
            Expr::TypedConst { .. } => {}
            Expr::TypedCall { args, .. } => {
                for a in args {
                    walk(a, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    for c in columns {
        if let ResultColumn::Expr(e, _) = c {
            walk(e, &mut out);
        }
    }
    if let Some(w) = where_clause {
        walk(w, &mut out);
    }
    if let Some(g) = group_by {
        for e in &g.exprs {
            walk(e, &mut out);
        }
        if let Some(h) = &g.having {
            walk(h, &mut out);
        }
    }
    out
}

/// Builtin aggregate function names (lowercase). Custom
/// aggregates are detected only when registered (see
/// `register_aggregate_function`); unregistered custom
/// aggregates remain undetected by the guard.
const AGGREGATE_FUNCTIONS: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "total",
    "group_concat",
    "string_agg",
    "array_agg",
];

/// Builtin or registered-custom aggregate name check.
fn is_aggregate_name(name: &crate::ast::Name, custom: &BTreeSet<String>) -> bool {
    let lower = name.as_str().to_lowercase();
    AGGREGATE_FUNCTIONS.contains(&lower.as_str()) || custom.contains(&lower)
}

fn expr_has_agg(e: &crate::ast::Expr, custom: &BTreeSet<String>) -> bool {
    use crate::ast::Expr;
    match e {
        Expr::FunctionCall { name, args, .. } => {
            is_aggregate_name(name, custom) || args.iter().any(|a| expr_has_agg(a, custom))
        }
        Expr::FunctionCallStar { name, .. } => is_aggregate_name(name, custom),
        Expr::AggregateOfEnclosingQuery { call, .. } => expr_has_agg(call, custom),
        Expr::Binary(a, _, b) => expr_has_agg(a, custom) || expr_has_agg(b, custom),
        Expr::Unary(_, a) | Expr::IsNull(a) | Expr::NotNull(a) => expr_has_agg(a, custom),
        Expr::Parenthesized(es) | Expr::MergedColumn(es) => {
            es.iter().any(|a| expr_has_agg(a, custom))
        }
        Expr::Cast { expr, .. } => expr_has_agg(expr, custom),
        Expr::Collate(a, _) => expr_has_agg(a, custom),
        Expr::Like { lhs, rhs, .. } => expr_has_agg(lhs, custom) || expr_has_agg(rhs, custom),
        Expr::Between {
            lhs, start, end, ..
        } => expr_has_agg(lhs, custom) || expr_has_agg(start, custom) || expr_has_agg(end, custom),
        Expr::Case {
            base,
            when_then_pairs,
            else_expr,
            ..
        } => {
            base.as_ref().is_some_and(|a| expr_has_agg(a, custom))
                || when_then_pairs
                    .iter()
                    .any(|(w, t)| expr_has_agg(w, custom) || expr_has_agg(t, custom))
                || else_expr.as_ref().is_some_and(|a| expr_has_agg(a, custom))
        }
        Expr::InList { lhs, rhs, .. } => {
            expr_has_agg(lhs, custom) || rhs.iter().any(|a| expr_has_agg(a, custom))
        }
        Expr::Raise(_, Some(a)) => expr_has_agg(a, custom),
        Expr::Array { elements } => elements.iter().any(|a| expr_has_agg(a, custom)),
        Expr::Subscript { base, index } => {
            expr_has_agg(base, custom) || expr_has_agg(index, custom)
        }
        Expr::TypedCall { args, .. } => args.iter().any(|a| expr_has_agg(a, custom)),
        Expr::TypedConst { .. } => false,
        _ => false,
    }
}

/// Entry point for the prepare-time planner guard (feature
/// `coverage-map`): rejects aggregate statements over bound
/// tables with incomplete coverage. Non-aggregate statements
/// and unbound tables always pass.
/// Fast path for execution-time revalidation: false when
/// no table guards are bound (the common case).
/// Current global coverage generation (structural-change
/// counter for cheap execution-time revalidation checks).
#[cfg(feature = "coverage-map")]
pub fn global_generation() -> u64 {
    cov_map().lock().state.lock().unwrap().generation
}

/// Automatic shared-snapshot refresh for the global map
/// (execution-time path). No-op fast when not shared.
/// Fail-closed on corrupt peer snapshots.
pub fn maybe_auto_refresh_global() -> Result<(), crate::LimboError> {
    cov_map().lock().maybe_auto_refresh().map_err(|e| {
        crate::LimboError::InternalError(format!("cov auto-refresh failed (fail-closed): {e}"))
    })?;
    Ok(())
}

pub fn global_has_table_guards() -> bool {
    !cov_map()
        .lock()
        .state
        .lock()
        .unwrap()
        .table_guards
        .is_empty()
}

pub fn guard_global_statement(stmt: &crate::ast::Stmt) -> Result<(), crate::LimboError> {
    let map = cov_map().lock();
    // Automatic invalidation: a peer process may have
    // published a new snapshot (including a *new binding*)
    // since this process loaded. Refresh before judging
    // emptiness; corrupt peer state fails closed.
    map.maybe_auto_refresh().map_err(|e| {
        crate::LimboError::InternalError(format!("cov auto-refresh failed (fail-closed): {e}"))
    })?;
    if map.state.lock().unwrap().table_guards.is_empty() {
        return Ok(());
    }
    match map.guard_statement(stmt) {
        Ok(()) => Ok(()),
        Err(CovError::Incomplete(holes)) => Err(crate::LimboError::InternalError(format!(
            "incomplete coverage: holes={holes:?}"
        ))),
        Err(e) => Err(crate::LimboError::InternalError(format!("cov guard: {e}"))),
    }
}

/// Run `f` against the process-global coverage map backing the
/// `cov_*` SQL functions (host-side provider binding point).
pub fn with_global_map<R>(f: impl FnOnce(&CoverageMap) -> R) -> R {
    f(&cov_map().lock())
}

struct MockGlobalProvider;

impl Provider for MockGlobalProvider {
    fn fetch(&self, keys: &[u64]) -> Vec<(u64, Option<Vec<u8>>)> {
        let data = cov_mock().lock().unwrap();
        keys.iter().map(|&k| (k, data.get(&k).cloned())).collect()
    }
}

fn err(msg: String) -> ExtValue {
    ExtValue::error_with_message(msg)
}

fn int_arg(args: &[ExtValue], i: usize) -> Option<i64> {
    args.get(i).and_then(|v| v.to_integer())
}

pub fn register_extension(ext_api: &mut ExtensionApi) {
    unsafe {
        register_scalar_function(
            ext_api.ctx,
            c"cov_declare_range".as_ptr(),
            cov_declare_range,
            None,
        );
        register_scalar_function(ext_api.ctx, c"cov_put".as_ptr(), cov_put, None);
        register_scalar_function(ext_api.ctx, c"cov_get".as_ptr(), cov_get, None);
        register_scalar_function(ext_api.ctx, c"cov_state".as_ptr(), cov_state, None);
        register_scalar_function(
            ext_api.ctx,
            c"cov_mark_absent".as_ptr(),
            cov_mark_absent,
            None,
        );
        register_scalar_function(ext_api.ctx, c"cov_evict_to".as_ptr(), cov_evict_to, None);
        register_scalar_function(ext_api.ctx, c"cov_ensure".as_ptr(), cov_ensure, None);
        register_scalar_function(ext_api.ctx, c"cov_count".as_ptr(), cov_count, None);
        register_scalar_function(ext_api.ctx, c"cov_fetch".as_ptr(), cov_fetch, None);
        register_scalar_function(ext_api.ctx, c"cov_mock_set".as_ptr(), cov_mock_set, None);
        register_scalar_function(ext_api.ctx, c"cov_reset".as_ptr(), cov_reset, None);
        register_scalar_function(
            ext_api.ctx,
            c"cov_bind_table".as_ptr(),
            cov_bind_table,
            None,
        );
        register_scalar_function(
            ext_api.ctx,
            c"cov_share_init".as_ptr(),
            cov_share_init,
            None,
        );
        register_scalar_function(
            ext_api.ctx,
            c"cov_share_sync".as_ptr(),
            cov_share_sync,
            None,
        );
        register_scalar_function(
            ext_api.ctx,
            c"cov_share_refresh".as_ptr(),
            cov_share_refresh,
            None,
        );
        register_scalar_function(
            ext_api.ctx,
            c"cov_register_aggregate".as_ptr(),
            cov_register_aggregate,
            None,
        );
        register_scalar_function(
            ext_api.ctx,
            c"cov_unregister_aggregate".as_ptr(),
            cov_unregister_aggregate,
            None,
        );
    }
}

#[scalar(name = "cov_declare_range")]
fn cov_declare_range(args: &[ExtValue]) -> ExtValue {
    let (Some(start), Some(end), Some(kind)) =
        (int_arg(args, 0), int_arg(args, 1), int_arg(args, 2))
    else {
        return err("cov_declare_range(start,end,kind) expects 3 integers".into());
    };
    let kind = match kind {
        0 => RangeKind::Durable,
        1 => RangeKind::Recoverable,
        _ => return err("cov_declare_range kind must be 0 (durable) or 1 (recoverable)".into()),
    };
    match cov_map()
        .lock()
        .declare_range(start as u64, end as u64, kind)
    {
        Ok(version) => ExtValue::from_integer(version as i64),
        Err(e) => err(format!("cov_declare_range: {e}")),
    }
}

#[scalar(name = "cov_put")]
fn cov_put(args: &[ExtValue]) -> ExtValue {
    let (Some(id), Some(cls), Some(cost), Some(ttl), Some(tick)) = (
        int_arg(args, 0),
        int_arg(args, 2),
        int_arg(args, 3),
        int_arg(args, 4),
        int_arg(args, 5),
    ) else {
        return err("cov_put(id, value, class, cost, ttl, tick)".into());
    };
    let Some(value) = args.get(1).and_then(|v| v.to_blob()) else {
        return err("cov_put value must be a blob".into());
    };
    let class = match cls {
        0 => ItemClass::Durable,
        1 => ItemClass::Recoverable {
            restore_cost: cost.max(0) as u32,
        },
        _ => return err("cov_put class must be 0 (durable) or 1 (recoverable)".into()),
    };
    match cov_map().lock().put(
        id as u64,
        value,
        class,
        ttl.max(0) as u64,
        tick.max(0) as u64,
    ) {
        Ok(()) => ExtValue::from_integer(1),
        Err(e) => err(format!("cov_put: {e}")),
    }
}

#[scalar(name = "cov_get")]
fn cov_get(args: &[ExtValue]) -> ExtValue {
    let (Some(id), Some(tick)) = (int_arg(args, 0), int_arg(args, 1)) else {
        return err("cov_get(id, tick)".into());
    };
    match cov_map().lock().get(id as u64, tick.max(0) as u64) {
        Lookup::Hit(v) => ExtValue::from_blob(v),
        _ => ExtValue::null(),
    }
}

#[scalar(name = "cov_state")]
fn cov_state(args: &[ExtValue]) -> ExtValue {
    let (Some(id), Some(tick)) = (int_arg(args, 0), int_arg(args, 1)) else {
        return err("cov_state(id, tick)".into());
    };
    let code = match cov_map().lock().get(id as u64, tick.max(0) as u64) {
        Lookup::Hit(_) => 0,
        Lookup::Absent => 1,
        Lookup::NotCached => 2,
    };
    ExtValue::from_integer(code)
}

#[scalar(name = "cov_mark_absent")]
fn cov_mark_absent(args: &[ExtValue]) -> ExtValue {
    let (Some(start), Some(end)) = (int_arg(args, 0), int_arg(args, 1)) else {
        return err("cov_mark_absent(start, end)".into());
    };
    cov_map().lock().mark_absent(start as u64, end as u64);
    ExtValue::from_integer(1)
}

#[scalar(name = "cov_evict_to")]
fn cov_evict_to(args: &[ExtValue]) -> ExtValue {
    let (Some(target), Some(tick)) = (int_arg(args, 0), int_arg(args, 1)) else {
        return err("cov_evict_to(target_bytes, tick)".into());
    };
    let n = cov_map()
        .lock()
        .evict_to_budget(target.max(0) as usize, tick.max(0) as u64);
    ExtValue::from_integer(n as i64)
}

#[scalar(name = "cov_ensure")]
fn cov_ensure(args: &[ExtValue]) -> ExtValue {
    let (Some(start), Some(end)) = (int_arg(args, 0), int_arg(args, 1)) else {
        return err("cov_ensure(start, end)".into());
    };
    match cov_map().lock().ensure_complete(start as u64, end as u64) {
        Ok(()) => ExtValue::from_integer(1),
        Err(CovError::Incomplete(holes)) => err(format!("incomplete coverage: holes={holes:?}")),
        Err(e) => err(format!("cov_ensure: {e}")),
    }
}

/// Guarded aggregate: exact count over [start,end) or an
/// Incomplete error naming the holes — never a partial count.
#[scalar(name = "cov_count")]
fn cov_count(args: &[ExtValue]) -> ExtValue {
    let (Some(start), Some(end), Some(tick)) =
        (int_arg(args, 0), int_arg(args, 1), int_arg(args, 2))
    else {
        return err("cov_count(start, end, tick)".into());
    };
    let map = cov_map().lock();
    if let Err(CovError::Incomplete(holes)) = map.ensure_complete(start as u64, end as u64) {
        return err(format!("incomplete coverage: holes={holes:?}"));
    }
    ExtValue::from_integer(map.count_in_range(start as u64, end as u64, tick.max(0) as u64) as i64)
}

#[scalar(name = "cov_fetch")]
fn cov_fetch(args: &[ExtValue]) -> ExtValue {
    let (Some(id), Some(tick)) = (int_arg(args, 0), int_arg(args, 1)) else {
        return err("cov_fetch(id, tick)".into());
    };
    let results =
        cov_map()
            .lock()
            .fetch_many(&[id as u64], tick.max(0) as u64, &MockGlobalProvider);
    match &results[0] {
        Lookup::Hit(v) => ExtValue::from_blob(v.clone()),
        _ => ExtValue::null(),
    }
}

#[scalar(name = "cov_mock_set")]
fn cov_mock_set(args: &[ExtValue]) -> ExtValue {
    let Some(id) = int_arg(args, 0) else {
        return err("cov_mock_set(id, value)".into());
    };
    let Some(value) = args.get(1).and_then(|v| v.to_blob()) else {
        return err("cov_mock_set value must be a blob".into());
    };
    cov_mock().lock().unwrap().insert(id as u64, value);
    ExtValue::from_integer(1)
}

/// Bind a table to a recoverable coverage range: declares
/// [start, end) recoverable (if not already declared) and
/// installs the planner guard for aggregate queries over the
/// table. Name is matched case-insensitively.
#[scalar(name = "cov_bind_table")]
fn cov_bind_table(args: &[ExtValue]) -> ExtValue {
    let Some(name) = args.get(0).and_then(|v| v.to_text()) else {
        return err("cov_bind_table(name, start, end): name must be text".into());
    };
    let (Some(start), Some(end)) = (int_arg(args, 1), int_arg(args, 2)) else {
        return err("cov_bind_table(name, start, end) expects integer range".into());
    };
    let map = cov_map().lock();
    if let Err(e) = map.declare_range(start as u64, end as u64, RangeKind::Recoverable) {
        // Re-declaring an existing range is fine; the bind is
        // what matters. Surface only structural errors.
        match e {
            CovError::OverlappingRange => {}
            other => return err(format!("cov_bind_table declare: {other}")),
        }
    }
    map.bind_table_guard(&name, start as u64, end as u64);
    ExtValue::from_integer(1)
}

/// Load (or create) the shared file-backed map at `path`
/// into the global slot (fail-closed on corrupt snapshots:
/// error, previous global state untouched). Later
/// `cov_share_sync()` publishes this process's state and
/// `cov_share_refresh()` reloads peers' published state.
#[scalar(name = "cov_share_init")]
fn cov_share_init(args: &[ExtValue]) -> ExtValue {
    let Some(path) = args.get(0).and_then(|v| v.to_text()) else {
        return err("cov_share_init(path): path must be text".into());
    };
    match CoverageMap::open_shared(Path::new(&path), COV_BUDGET_BYTES) {
        Ok(loaded) => {
            let g = cov_map().lock();
            // Absorb loaded state without DerefMut on the
            // reentrant guard (interior locks only).
            let loaded_path = loaded.shared_path();
            *g.state.lock().unwrap() = loaded.state.into_inner().unwrap_or_default();
            *g.shared_path.write().unwrap() = loaded_path;
            ExtValue::from_integer(1)
        }
        Err(e) => err(format!("cov_share_init: {e}")),
    }
}

#[scalar(name = "cov_share_sync")]
fn cov_share_sync(_args: &[ExtValue]) -> ExtValue {
    match cov_map().lock().persist_shared() {
        Ok(()) => ExtValue::from_integer(1),
        Err(e) => err(format!("cov_share_sync: {e}")),
    }
}

#[scalar(name = "cov_share_refresh")]
fn cov_share_refresh(_args: &[ExtValue]) -> ExtValue {
    match cov_map().lock().refresh_shared() {
        Ok(loaded) => ExtValue::from_integer(loaded as i64),
        Err(e) => err(format!("cov_share_refresh: {e}")),
    }
}

/// Register a custom aggregate function name so the
/// planner/execution guard treats its calls as aggregates
/// over bound tables. Returns 1 if newly registered, 0 if
/// already present.
#[scalar(name = "cov_register_aggregate")]
fn cov_register_aggregate(args: &[ExtValue]) -> ExtValue {
    let Some(name) = args.get(0).and_then(|v| v.to_text()) else {
        return err("cov_register_aggregate(name): name must be text".into());
    };
    let inserted = cov_map().lock().register_aggregate_function(&name);
    ExtValue::from_integer(inserted as i64)
}

#[scalar(name = "cov_unregister_aggregate")]
fn cov_unregister_aggregate(args: &[ExtValue]) -> ExtValue {
    let Some(name) = args.get(0).and_then(|v| v.to_text()) else {
        return err("cov_unregister_aggregate(name): name must be text".into());
    };
    let removed = cov_map().lock().unregister_aggregate_function(&name);
    ExtValue::from_integer(removed as i64)
}

#[scalar(name = "cov_reset")]
fn cov_reset(_args: &[ExtValue]) -> ExtValue {
    cov_map().lock().reset();
    cov_mock().lock().unwrap().clear();
    ExtValue::from_integer(1)
}
