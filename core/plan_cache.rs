//! Bounded per-connection plan cache (T15 slice 1, opt-in).
//!
//! Caches finished `Arc<PreparedProgram>` values keyed by
//! (canonical parsed command, prepare-context generation, per-database
//! schema cookies, dialect). Plans are reused only with a fresh
//! `ProgramState` per statement, exactly like the existing sdk-kit
//! `prepare_cached`; parameter values are never part of the key.
//! Execution-time schema-cookie checks remain the backstop for
//! cross-process DDL. Results are never cached in this slice.

use crate::sync::Arc;
use crate::vdbe::{PreparedProgram, Program};
use crate::{Connection, QueryMode};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub(crate) const PLAN_CACHE_MAX_ENTRIES: usize = 128;
pub(crate) const PLAN_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PlanCacheKey {
    cmd: String,
    generation: u64,
    cookies: Vec<(usize, u32)>,
    dialect: &'static str,
}

impl PlanCacheKey {
    pub(crate) fn new(
        cmd: String,
        generation: u64,
        cookies: Vec<(usize, u32)>,
        dialect: &'static str,
    ) -> Self {
        Self {
            cmd,
            generation,
            cookies,
            dialect,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PlanCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub evictions: u64,
    pub bypassed: u64,
    pub entries: usize,
    pub est_bytes: usize,
}

struct CacheEntry {
    program: Arc<PreparedProgram>,
    est_bytes: usize,
}

#[derive(Default)]
struct PlanCacheState {
    map: HashMap<PlanCacheKey, CacheEntry>,
    order: VecDeque<PlanCacheKey>,
    est_bytes: usize,
    hits: u64,
    misses: u64,
    inserts: u64,
    evictions: u64,
    bypassed: u64,
}

pub struct PlanCache {
    enabled: AtomicBool,
    state: Mutex<PlanCacheState>,
}

impl PlanCache {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            state: Mutex::new(PlanCacheState::default()),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
    }

    pub fn note_bypass(&self) {
        self.state.lock().unwrap().bypassed += 1;
    }

    pub fn lookup(&self, key: &PlanCacheKey, connection: &Connection) -> Option<Program> {
        let arc = {
            let mut state = self.state.lock().unwrap();
            match state.map.get(key) {
                Some(entry) => {
                    let arc = entry.program.clone();
                    state.hits += 1;
                    arc
                }
                None => {
                    state.misses += 1;
                    return None;
                }
            }
        };
        if !arc.is_compatible_with(connection) {
            // Stale-context entry: drop it and report a miss. The
            // caller recompiles; execution-time cookie checks remain
            // the backstop for cross-process DDL.
            let mut state = self.state.lock().unwrap();
            if let Some(old) = state.map.remove(key) {
                state.est_bytes = state.est_bytes.saturating_sub(old.est_bytes);
                state.order.retain(|k| k != key);
            }
            state.hits -= 1;
            state.misses += 1;
            return None;
        }
        Some(Program::from_prepared(arc))
    }

    pub fn insert(&self, key: PlanCacheKey, program: &Program, _mode: QueryMode) {
        let est_bytes = program
            .prepared
            .insns
            .len()
            .saturating_add(std::mem::size_of_val(&program.prepared.insns[..]))
            .saturating_add(program.prepared.sql.len())
            .saturating_add(key.cmd.len());
        if est_bytes > PLAN_CACHE_MAX_BYTES {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if let Some(old) = state.map.remove(&key) {
            state.est_bytes = state.est_bytes.saturating_sub(old.est_bytes);
            state.order.retain(|k| k != &key);
        }
        while state.map.len() >= PLAN_CACHE_MAX_ENTRIES
            || state.est_bytes.saturating_add(est_bytes) > PLAN_CACHE_MAX_BYTES
        {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            if let Some(evicted) = state.map.remove(&oldest) {
                state.est_bytes = state.est_bytes.saturating_sub(evicted.est_bytes);
                state.evictions += 1;
            }
        }
        state.est_bytes = state.est_bytes.saturating_add(est_bytes);
        state.order.push_back(key.clone());
        state.map.insert(
            key,
            CacheEntry {
                program: program.prepared.clone(),
                est_bytes,
            },
        );
        state.inserts += 1;
    }

    pub fn stats(&self) -> PlanCacheStats {
        let state = self.state.lock().unwrap();
        PlanCacheStats {
            hits: state.hits,
            misses: state.misses,
            inserts: state.inserts,
            evictions: state.evictions,
            bypassed: state.bypassed,
            entries: state.map.len(),
            est_bytes: state.est_bytes,
        }
    }
}
