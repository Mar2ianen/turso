//! RAM-only compressed page tier (feature `compressed-page-cache`).
//!
//! When the page cache evicts a clean page, its contents may be
//! kept here in compressed form instead of being dropped, until
//! a byte budget forces them out. On a later cache miss the
//! entry is decompressed and promoted back to a live page.
//! This is purely a memory-side cache: the on-disk format is
//! unchanged, and any doubt (invalidation paths in
//! `page_cache.rs`) drops entries rather than risking stale data.
//!
//! Codec: a small greedy LZ77 over 4-byte hashes, format:
//! - token `< 128`: literal run of `token + 1` bytes follows.
//! - token `>= 128`: match, length `(token - 128) + 3` (3..=130),
//!   followed by a u16 big-endian back-offset (1..=65535);
//!   overlapping copies are allowed (standard LZ77 semantics).
//!   The decoder is fully bounds-checked and returns `None` on
//!   any malformed stream. Deterministic: same input → same bytes.

use crate::alloc::Vec;
use rustc_hash::FxHashMap as HashMap;

/// Pages are at most 64 KiB in SQLite's format; the 16-bit match
/// offset covers any single page with room to spare.
const HASH_BITS: u32 = 12;
const HASH_SIZE: usize = 1 << HASH_BITS;
const MAX_OFFSET: usize = u16::MAX as usize;
const MAX_MATCH: usize = 130;
const MIN_MATCH: usize = 4;

fn hash4(b: &[u8]) -> usize {
    let v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    ((v.wrapping_mul(0x9E37_79B1)) >> (32 - HASH_BITS)) as usize & (HASH_SIZE - 1)
}

/// Compress `input` into the token stream described above.
pub fn compress(input: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(input.len() / 2 + 16);
    let mut table = vec![0u32; HASH_SIZE]; // position+1, 0 = empty
    let mut anchor = 0usize;
    let mut pos = 0usize;
    let emit_literals = |out: &mut Vec<u8>, lits: &[u8]| {
        for chunk in lits.chunks(128) {
            out.push((chunk.len() - 1) as u8);
            out.extend_from_slice(chunk);
        }
    };
    while pos + MIN_MATCH <= input.len() {
        let h = hash4(&input[pos..pos + 4]);
        let cand = table[h];
        table[h] = (pos + 1) as u32;
        if cand == 0 {
            pos += 1;
            continue;
        }
        let cand_pos = (cand - 1) as usize;
        let dist = pos - cand_pos;
        if dist == 0 || dist > MAX_OFFSET {
            pos += 1;
            continue;
        }
        // Extend the match (bounded by input end and MAX_MATCH).
        let max_len = MAX_MATCH.min(input.len() - pos);
        let mut len = 0usize;
        while len < max_len && input[cand_pos + len] == input[pos + len] {
            len += 1;
        }
        if len < MIN_MATCH {
            pos += 1;
            continue;
        }
        emit_literals(&mut out, &input[anchor..pos]);
        out.push((len - 3 + 128) as u8);
        out.extend_from_slice(&(dist as u16).to_be_bytes());
        pos += len;
        anchor = pos;
        // Seed the table at the match tail for following matches.
        if pos + MIN_MATCH <= input.len() {
            let h2 = hash4(&input[pos - 1..pos + 3]);
            table[h2] = pos as u32; // pos-1 stored as (pos-1)+1
        }
    }
    emit_literals(&mut out, &input[anchor..]);
    out
}

/// Decompress `input`; the output must be exactly `expected`
/// bytes or the result is `None`.
pub fn decompress(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(expected);
    let mut i = 0usize;
    while i < input.len() {
        let tag = input[i];
        i += 1;
        if tag < 128 {
            let n = tag as usize + 1;
            if i + n > input.len() || out.len() + n > expected {
                return None;
            }
            out.extend_from_slice(&input[i..i + n]);
            i += n;
        } else {
            let len = (tag - 128) as usize + 3;
            if i + 2 > input.len() {
                return None;
            }
            let off = u16::from_be_bytes([input[i], input[i + 1]]) as usize;
            i += 2;
            if off == 0 || off > out.len() || out.len() + len > expected {
                return None;
            }
            let start = out.len() - off;
            for k in 0..len {
                let b = out[start + k];
                out.push(b);
            }
        }
    }
    if out.len() == expected {
        Some(out)
    } else {
        None
    }
}

struct TierEntry {
    data: Vec<u8>,
    raw_len: usize,
    last_tick: u64,
    promotions: u32,
}

/// Bounded compressed-page store. `bytes` tracks the sum of
/// compressed entry sizes against `budget`.
pub struct CompressedTier {
    budget: usize,
    bytes: usize,
    entries: HashMap<crate::storage::page_cache::PageCacheKey, TierEntry>,
    tick: u64,
    /// (tick, count) of recent promotions per key, for demotion
    /// hysteresis: a page promoted recently must compress better
    /// (ratio < 0.70) to be retained again.
    recently_promoted: HashMap<crate::storage::page_cache::PageCacheKey, (u64, u32)>,
}

/// Retain threshold for a page's first demotion.
const RETAIN_RATIO_NUM: usize = 85;
const RETAIN_RATIO_DEN: usize = 100;
/// Stricter threshold for re-demotion after a recent promotion
/// (hysteresis against promote/demote thrash).
const REDEEMOTE_RATIO_NUM: usize = 70;

impl CompressedTier {
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            bytes: 0,
            entries: HashMap::default(),
            tick: 0,
            recently_promoted: HashMap::default(),
        }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// Try to retain `raw` (a full page image) under `key`.
    /// Returns true iff retained. Applies the benefit ratio
    /// gate (with hysteresis) and budget enforcement (LRU-ish
    /// eviction: lowest (promotions, last_tick) first).
    pub fn retain(&mut self, key: crate::storage::page_cache::PageCacheKey, raw: &[u8]) -> bool {
        if raw.is_empty() || self.budget == 0 {
            return false;
        }
        let tick = self.next_tick();
        let compressed = compress(raw);
        let (ratio_num, _den) = match self.recently_promoted.get(&key) {
            Some((ptick, _)) if tick.saturating_sub(*ptick) < 1024 => {
                (REDEEMOTE_RATIO_NUM, RETAIN_RATIO_DEN)
            }
            _ => (RETAIN_RATIO_NUM, RETAIN_RATIO_DEN),
        };
        // compressed/raw < num/100  <=>  compressed*100 < raw*num
        if compressed.len() * 100 >= raw.len() * ratio_num {
            return false;
        }
        if compressed.len() > self.budget {
            return false;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.bytes -= old.data.len();
        }
        // Evict coldest entries until the new one fits.
        while self.bytes + compressed.len() > self.budget {
            let victim = self
                .entries
                .iter()
                .min_by_key(|(_, e)| (e.promotions, e.last_tick))
                .map(|(k, _)| *k);
            let Some(victim) = victim else { break };
            if let Some(ev) = self.entries.remove(&victim) {
                self.bytes -= ev.data.len();
            }
        }
        if self.bytes + compressed.len() > self.budget {
            return false;
        }
        self.bytes += compressed.len();
        let promotions = self
            .recently_promoted
            .get(&key)
            .map(|(_, c)| *c)
            .unwrap_or(0);
        self.entries.insert(
            key,
            TierEntry {
                data: compressed,
                raw_len: raw.len(),
                last_tick: tick,
                promotions,
            },
        );
        true
    }

    /// Remove and decompress the entry for `key`, if present and
    /// well-formed. Records the promotion for hysteresis.
    pub fn promote(&mut self, key: crate::storage::page_cache::PageCacheKey) -> Option<Vec<u8>> {
        let entry = self.entries.remove(&key)?;
        self.bytes -= entry.data.len();
        let raw = decompress(&entry.data, entry.raw_len)?;
        let tick = self.next_tick();
        let recents = self.recently_promoted.entry(key).or_insert((tick, 0));
        recents.0 = tick;
        recents.1 += 1;
        if self.recently_promoted.len() > 8192 {
            self.recently_promoted.clear();
        }
        Some(raw)
    }

    pub fn invalidate(&mut self, key: crate::storage::page_cache::PageCacheKey) {
        if let Some(old) = self.entries.remove(&key) {
            self.bytes -= old.data.len();
        }
    }

    pub fn clear_all(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}
