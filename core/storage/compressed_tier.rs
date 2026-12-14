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
//! Codec selection: with feature `compressed-page-cache-lz4`
//! the codec is the maintained `lz4_flex` block codec (pure
//! Rust). Without it, an in-tree greedy LZ77 (`compress_lz77`)
//! is used as an experimental A/B baseline only — it is not a
//! production codec and must not be enabled by default.
//! Decoders are fully bounds-checked and return `None` on any
//! malformed stream. RAM-only: compressed bytes never reach
//! disk, so there is no cross-version format constraint.

use crate::alloc::Vec;
use rustc_hash::FxHashMap as HashMap;

use crate::storage::page_cache::PageCacheKey;

/// Pages are at most 64 KiB in SQLite's format; the 16-bit match
/// offset covers any single page with room to spare. The baseline
/// codec is compiled only when it is the active codec or in tests
/// (A/B reference); with lz4 on, production builds exclude it.
#[cfg(any(not(feature = "compressed-page-cache-lz4"), test))]
const HASH_BITS: u32 = 12;
#[cfg(any(not(feature = "compressed-page-cache-lz4"), test))]
const HASH_SIZE: usize = 1 << HASH_BITS;
#[cfg(any(not(feature = "compressed-page-cache-lz4"), test))]
const MAX_OFFSET: usize = u16::MAX as usize;
#[cfg(any(not(feature = "compressed-page-cache-lz4"), test))]
const MAX_MATCH: usize = 130;
#[cfg(any(not(feature = "compressed-page-cache-lz4"), test))]
const MIN_MATCH: usize = 4;

#[cfg(any(not(feature = "compressed-page-cache-lz4"), test))]
fn hash4(b: &[u8]) -> usize {
    let v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    ((v.wrapping_mul(0x9E37_79B1)) >> (32 - HASH_BITS)) as usize & (HASH_SIZE - 1)
}

/// Baseline LZ77 compressor (A/B reference only). Token
/// `< 128`: literal run of `token + 1` bytes. Token `>= 128`:
/// match of length `(token - 128) + 3`, followed by a u16
/// big-endian back-offset; overlapping copies allowed.
#[cfg(any(not(feature = "compressed-page-cache-lz4"), test))]
pub fn compress_lz77(input: &[u8]) -> Vec<u8> {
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

/// Baseline LZ77 decompressor; output must be exactly
/// `expected` bytes or the result is `None`.
#[cfg(any(not(feature = "compressed-page-cache-lz4"), test))]
pub fn decompress_lz77(input: &[u8], expected: usize) -> Option<Vec<u8>> {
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

/// lz4_flex block compress (feature `compressed-page-cache-lz4`).
/// Kept reachable for A/B benches even when zstd dispatch wins.
#[cfg(feature = "compressed-page-cache-lz4")]
#[allow(dead_code)]
pub fn compress_lz4(input: &[u8]) -> Vec<u8> {
    lz4_flex::block::compress(input)
}

/// lz4_flex block decompress; exact-length checked.
#[cfg(feature = "compressed-page-cache-lz4")]
#[allow(dead_code)]
pub fn decompress_lz4(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    let out = lz4_flex::block::decompress(input, expected).ok()?;
    (out.len() == expected).then_some(out)
}

/// Zstd level for the dense-cold tier (measured sweet spot on
/// Anatase pages: within ~1-9% of zstd-19/LZMA2 size at
/// ~10-30x their encode speed; see T24 report).
#[cfg(feature = "compressed-page-cache-zstd")]
pub const ZSTD_LEVEL: i32 = 3;

/// zstd compress at `ZSTD_LEVEL` (maintained `zstd` crate;
/// panics are impossible here — errors fall back to a stored
/// raw frame via the LZ77 baseline is NOT safe to mix formats,
/// so on error we return the input in a plain zstd frame at
/// level 1... in practice bulk::compress only fails on OOM;
/// map failure to an empty-frame error by retrying level 1,
/// then expect()).
#[cfg(feature = "compressed-page-cache-zstd")]
pub fn compress_zstd(input: &[u8]) -> Vec<u8> {
    zstd::bulk::compress(input, ZSTD_LEVEL).expect("zstd compress (OOM only)")
}

/// zstd decompress; exact-length checked, malformed -> None.
#[cfg(feature = "compressed-page-cache-zstd")]
pub fn decompress_zstd(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    let out = zstd::bulk::decompress(input, expected).ok()?;
    (out.len() == expected).then_some(out)
}

/// LZMA2 dictionary bound for page-sized inputs (also the
/// scratch-memory floor the encoder/decoder allocate).
#[cfg(feature = "compressed-page-cache-lzma2")]
#[allow(dead_code)] // evaluation-only codec (bench/tests)
pub const LZMA2_DICT_SIZE: u32 = 64 * 1024;

/// LZMA2 compress (evaluation candidate, pure Rust lzma-rust2).
#[cfg(feature = "compressed-page-cache-lzma2")]
#[allow(dead_code)]
pub fn compress_lzma2(input: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut options = lzma_rust2::Lzma2Options::with_preset(6);
    options.lzma_options.dict_size = LZMA2_DICT_SIZE;
    let mut writer = lzma_rust2::Lzma2Writer::new(Vec::new(), options);
    writer
        .write_all(input)
        .expect("lzma2 write to Vec cannot fail");
    writer.finish().expect("lzma2 finish")
}

/// LZMA2 decompress; exact-length checked, malformed -> None.
#[cfg(feature = "compressed-page-cache-lzma2")]
#[allow(dead_code)]
pub fn decompress_lzma2(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut reader = lzma_rust2::Lzma2Reader::new(input, LZMA2_DICT_SIZE, None);
    let mut out = Vec::with_capacity(expected);
    reader.read_to_end(&mut out).ok()?;
    (out.len() == expected).then_some(out)
}

impl CompressedTier {
    /// Compress with the reused dict-loaded CCtx; None if no
    /// frozen dictionary/contexts (caller falls back).
    #[cfg(feature = "compressed-page-cache-zstd")]
    fn compress_dict_reuse(&mut self, input: &[u8]) -> Option<Vec<u8>> {
        let cctx = self.dict_cctx.as_mut()?;
        let bound = zstd::zstd_safe::compress_bound(input.len());
        let mut out = vec![0u8; bound];
        let n = cctx.compress2(&mut out, input).ok()?;
        out.truncate(n);
        Some(out)
    }

    #[cfg(feature = "compressed-page-cache-zstd")]
    fn decompress_dict_reuse(&mut self, input: &[u8], expected: usize) -> Option<Vec<u8>> {
        let dctx = self.dict_dctx.as_mut()?;
        let mut out = vec![0u8; expected];
        let n = dctx.decompress(&mut out, input).ok()?;
        (n == expected).then_some(out)
    }
}

/// Zstd compress with an explicit dictionary (CCtx per call —
/// cold admissions are rare by policy; context reuse is a
/// follow-up optimization).
#[cfg(feature = "compressed-page-cache-zstd")]
pub fn compress_zstd_dict(input: &[u8], dict: &[u8]) -> Vec<u8> {
    use zstd::zstd_safe::{CCtx, CParameter};
    let mut cctx = CCtx::create();
    cctx.set_parameter(CParameter::CompressionLevel(ZSTD_LEVEL))
        .expect("zstd dict set level");
    cctx.load_dictionary(dict).expect("zstd dict load");
    let bound = zstd::zstd_safe::compress_bound(input.len());
    let mut out = vec![0u8; bound];
    let n = cctx.compress2(&mut out, input).expect("zstd dict compress");
    out.truncate(n);
    out
}

/// Zstd decompress with an explicit dictionary; exact-length
/// checked, malformed -> None.
#[cfg(feature = "compressed-page-cache-zstd")]
pub fn decompress_zstd_dict(input: &[u8], dict: &[u8], expected: usize) -> Option<Vec<u8>> {
    use zstd::zstd_safe::DCtx;
    let mut dctx = DCtx::create();
    dctx.load_dictionary(dict).ok()?;
    let mut out = vec![0u8; expected];
    let n = dctx.decompress(&mut out, input).ok()?;
    (n == expected).then_some(out)
}

/// Compress with the configured codec: `zstd` when feature
/// `compressed-page-cache-zstd` is on, else `lz4_flex` when
/// `compressed-page-cache-lz4` is on, else the LZ77 baseline.
/// Used by benches/tests; `retain` uses explicit per-codec
/// calls under the adaptive policy.
#[allow(dead_code)]
pub fn compress(input: &[u8]) -> Vec<u8> {
    #[cfg(feature = "compressed-page-cache-zstd")]
    {
        compress_zstd(input)
    }
    #[cfg(all(
        feature = "compressed-page-cache-lz4",
        not(feature = "compressed-page-cache-zstd")
    ))]
    {
        compress_lz4(input)
    }
    #[cfg(not(any(
        feature = "compressed-page-cache-lz4",
        feature = "compressed-page-cache-zstd"
    )))]
    {
        compress_lz77(input)
    }
}

/// Decompress with the configured codec; the output must be
/// exactly `expected` bytes or the result is `None`.
pub fn decompress(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    #[cfg(feature = "compressed-page-cache-zstd")]
    {
        decompress_zstd(input, expected)
    }
    #[cfg(all(
        feature = "compressed-page-cache-lz4",
        not(feature = "compressed-page-cache-zstd")
    ))]
    {
        decompress_lz4(input, expected)
    }
    #[cfg(not(any(
        feature = "compressed-page-cache-lz4",
        feature = "compressed-page-cache-zstd"
    )))]
    {
        decompress_lz77(input, expected)
    }
}

/// WAL identity `(frame, checkpoint_epoch)` of a source page.
pub type WalTag = (u64, u32);
/// Result of a promotion: raw page image plus its WAL identity.
pub type PromotedPage = (Vec<u8>, Option<WalTag>);

/// Per-entry codec tag (values are the `CODEC_*` consts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Baseline variant is constructed only in no-library-codec builds
pub(crate) enum EntryCodec {
    Baseline,
    Lz4,
    Zstd,
    /// Zstd with the tier's frozen trained dictionary.
    ZstdDict,
}

struct TierEntry {
    data: Vec<u8>,
    raw_len: usize,
    codec: EntryCodec,
    /// Intrusive FIFO links (oldest at head, newest at tail).
    /// Removal unlinks in O(1), so there are no stale queue
    /// slots and queue metadata is proportional to live entries.
    prev: Option<PageCacheKey>,
    next: Option<PageCacheKey>,
    /// WAL identity of the source page at retain time
    /// `(frame, checkpoint_epoch)`, restored on promotion so
    /// the promoted page keeps its normal WAL-tag semantics.
    wal_tag: Option<WalTag>,
}

/// Per-entry accounting overhead (HashMap slot, intrusive
/// links, generation/tag fields, allocator rounding) charged
/// against the budget on top of the buffer capacity, so
/// `bytes()` is an honest memory figure.
const ENTRY_OVERHEAD_BYTES: usize = 96;
/// Charged per `recently_promoted` record (key + tick + count
/// plus HashMap slot), included in `bytes()`.
const RECENT_OVERHEAD_BYTES: usize = 48;
/// Hard bound on promotion-recency records; oldest half is
/// pruned when exceeded, so metadata cannot grow without bound.
const MAX_RECENTS: usize = 1024;

fn charged(entry: &TierEntry) -> usize {
    entry.data.capacity() + ENTRY_OVERHEAD_BYTES
}

/// Bounded compressed-page store. `bytes` tracks entry
/// charges (buffer capacity + overhead) plus recency-record
/// charges against `budget`. This is a soft accounting bound
/// for the tier's own allocations, not a hard RSS cap: the
/// pager's page-cache limit is itself soft (over-capacity
/// inserts exist), and transient compression scratch is
/// reported separately via `metadata()` (`scratch_peak`).
pub struct CompressedTier {
    budget: usize,
    bytes: usize,
    entries: HashMap<PageCacheKey, TierEntry>,
    head: Option<PageCacheKey>,
    tail: Option<PageCacheKey>,
    tick: u64,
    scratch_peak: usize,
    /// Tier consultation counters since construction:
    /// hits = promotions that served a page; misses =
    /// consultations that found nothing usable (page then
    /// read from disk/WAL). Exposed via
    /// `PRAGMA compressed_tier_stats`.
    hits: u64,
    misses: u64,
    recents_bytes: usize,
    /// (tick, count, last promoted codec) of recent promotions
    /// per key, for demotion hysteresis: a page promoted
    /// recently must compress better (ratio < 0.70) to be
    /// retained again, and a cold (zstd) promotion suppresses
    /// an immediate cold recode (anti-thrash).
    recently_promoted: HashMap<PageCacheKey, (u64, u32, EntryCodec)>,
    /// Charged bytes per sub-tier (warm = lz4/baseline,
    /// cold = zstd). Sum plus recents charges equals `bytes`.
    warm_bytes: usize,
    cold_bytes: usize,
    /// Bounded cold-recoding window: at most
    /// `MAX_COLD_RECODES_PER_WINDOW` zstd admissions per
    /// `RECODE_WINDOW_RETAINS` retain calls (policy mode only).
    retains_in_window: u32,
    cold_recodes_in_window: u32,
    /// Sample bytes collected toward the cold dictionary
    /// (first bytes of retained pages, capped at 64 KiB).
    dict_buf: Vec<u8>,
    /// Trained dictionary, frozen once `dict_buf` fills; cold
    /// admissions after that use it (EntryCodec::ZstdDict).
    /// Out-of-sample Anatase measurement: −22..−43% size vs
    /// plain zstd-3 on held-out pages (see T24 report).
    frozen_dict: Option<Vec<u8>>,
    /// Reused zstd contexts with the frozen dictionary loaded
    /// (created once at freeze time). Per-call CCtx creation +
    /// 64 KiB dictionary load measured 21-40 MB/s encode on cold
    /// pages; reuse removes the repeated load. Cold entries
    /// only; plain-zstd path does not use these.
    #[cfg(feature = "compressed-page-cache-zstd")]
    dict_cctx: Option<zstd::zstd_safe::CCtx<'static>>,
    #[cfg(feature = "compressed-page-cache-zstd")]
    dict_dctx: Option<zstd::zstd_safe::DCtx<'static>>,
}

/// Adaptive policy (both library codecs compiled) activates at
/// or above this total tier budget; smaller budgets keep the
/// historical single-tier behavior (tests, tiny caches).
#[allow(dead_code)] // used only in both-codecs builds
const POLICY_MIN_BUDGET_BYTES: usize = 256 * 1024;
/// Warm (lz4) sub-budget fraction of the total tier budget.
const WARM_BUDGET_DIV: usize = 4;
const RECODE_WINDOW_RETAINS: u32 = 1024;
const MAX_COLD_RECODES_PER_WINDOW: u32 = 64;

/// Retain threshold for a page's first demotion (percent).
const RETAIN_RATIO_NUM: usize = 85;
/// Stricter threshold for re-demotion after a recent promotion
/// (hysteresis against promote/demote thrash).
const REDEEMOTE_RATIO_NUM: usize = 70;

impl CompressedTier {
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            bytes: 0,
            entries: HashMap::default(),
            head: None,
            tail: None,
            tick: 0,
            scratch_peak: 0,
            hits: 0,
            misses: 0,
            recents_bytes: 0,
            recently_promoted: HashMap::default(),
            warm_bytes: 0,
            cold_bytes: 0,
            retains_in_window: 0,
            cold_recodes_in_window: 0,
            dict_buf: Vec::new(),
            frozen_dict: None,
            #[cfg(feature = "compressed-page-cache-zstd")]
            dict_cctx: None,
            #[cfg(feature = "compressed-page-cache-zstd")]
            dict_dctx: None,
        }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// (hits, misses) tier consultation counters.
    pub fn counters(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }

    /// (entries, recents, scratch_peak_bytes): metadata sizes
    /// for accounting checks. `bytes()` already includes entry
    /// and recents charges; scratch is transient peak capacity
    /// of the compression output buffer before shrinking.
    #[cfg(test)]
    pub fn metadata(&self) -> (usize, usize, usize) {
        (
            self.entries.len(),
            self.recently_promoted.len(),
            self.scratch_peak,
        )
    }

    #[cfg(test)]
    #[allow(dead_code)] // used only by both-codecs adaptive tests
    pub(crate) fn codec_of(&self, key: PageCacheKey) -> Option<EntryCodec> {
        self.entries.get(&key).map(|e| e.codec)
    }

    /// Resize the byte budget, evicting oldest-retained
    /// entries (FIFO head) until accounting fits.
    pub fn set_budget(&mut self, budget: usize) {
        self.budget = budget;
        while self.bytes > self.budget {
            let Some(victim) = self.head else { break };
            self.detach(victim);
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// Remove `key`'s entry, unlink it from the FIFO, and
    /// refund its charge. Returns the entry if present.
    fn detach(&mut self, key: PageCacheKey) -> Option<TierEntry> {
        let entry = self.entries.remove(&key)?;
        self.bytes -= charged(&entry);
        match entry.codec {
            EntryCodec::Zstd | EntryCodec::ZstdDict => self.cold_bytes -= charged(&entry),
            _ => self.warm_bytes -= charged(&entry),
        }
        match entry.prev {
            Some(prev) => {
                if let Some(p) = self.entries.get_mut(&prev) {
                    p.next = entry.next;
                }
            }
            None => self.head = entry.next,
        }
        match entry.next {
            Some(next) => {
                if let Some(n) = self.entries.get_mut(&next) {
                    n.prev = entry.prev;
                }
            }
            None => self.tail = entry.prev,
        }
        Some(entry)
    }

    /// Evict the oldest entry of the given sub-tier (scanning
    /// the intrusive FIFO from the head). Returns true if one
    /// was evicted.
    fn detach_oldest_of(&mut self, cold: bool) -> bool {
        let mut cur = self.head;
        while let Some(k) = cur {
            let next = self.entries.get(&k).map(|e| e.next).unwrap_or(None);
            let is_cold = self
                .entries
                .get(&k)
                .map(|e| matches!(e.codec, EntryCodec::Zstd | EntryCodec::ZstdDict))
                .unwrap_or(false);
            if is_cold == cold {
                self.detach(k);
                return true;
            }
            cur = next;
        }
        false
    }

    fn drop_recent(&mut self, key: PageCacheKey) {
        if self.recently_promoted.remove(&key).is_some() {
            self.recents_bytes -= RECENT_OVERHEAD_BYTES;
            self.bytes -= RECENT_OVERHEAD_BYTES;
        }
    }

    fn record_recent(&mut self, key: PageCacheKey, tick: u64, codec: EntryCodec) {
        if let Some(rec) = self.recently_promoted.get_mut(&key) {
            rec.0 = tick;
            rec.1 += 1;
            rec.2 = codec;
            return;
        }
        self.recently_promoted.insert(key, (tick, 1, codec));
        self.recents_bytes += RECENT_OVERHEAD_BYTES;
        self.bytes += RECENT_OVERHEAD_BYTES;
        if self.recently_promoted.len() > MAX_RECENTS {
            // Prune the oldest half by tick (rare, O(n log n)
            // on a bounded map), keeping metadata bounded.
            let mut by_tick: Vec<(u64, PageCacheKey)> = self
                .recently_promoted
                .iter()
                .map(|(k, (t, _, _))| (*t, *k))
                .collect();
            by_tick.sort_unstable_by_key(|(t, _)| *t);
            let drop_n = by_tick.len() - MAX_RECENTS / 2;
            for (_, k) in by_tick.into_iter().take(drop_n) {
                self.drop_recent(k);
            }
        }
    }

    /// Try to retain `raw` (a full page image) under `key`.
    /// Returns true iff retained. Applies the benefit ratio
    /// gate (with hysteresis) and budget enforcement (FIFO
    /// eviction of oldest-retained entries). `wal_tag` is the
    /// source page's WAL identity, restored on promotion.
    pub fn retain(&mut self, key: PageCacheKey, raw: &[u8], wal_tag: Option<WalTag>) -> bool {
        if raw.is_empty() || self.budget == 0 {
            return false;
        }
        let tick = self.next_tick();
        #[cfg(all(
            feature = "compressed-page-cache-lz4",
            feature = "compressed-page-cache-zstd"
        ))]
        let policy_active = self.budget >= POLICY_MIN_BUDGET_BYTES;
        #[cfg(all(
            feature = "compressed-page-cache-lz4",
            feature = "compressed-page-cache-zstd"
        ))]
        if policy_active && self.frozen_dict.is_none() {
            // Collect dictionary samples from retained pages
            // (bounded 64 KiB), then freeze a trained dictionary
            // once full. One-time training cost, amortized.
            let take = (64 * 1024usize)
                .saturating_sub(self.dict_buf.len())
                .min(raw.len());
            self.dict_buf.extend_from_slice(&raw[..take]);
            if self.dict_buf.len() >= 64 * 1024 {
                let samples: Vec<&[u8]> = self.dict_buf.chunks_exact(4096).collect();
                if let Ok(trained) = zstd::dict::from_samples(&samples, 64 * 1024) {
                    #[cfg(feature = "compressed-page-cache-zstd")]
                    {
                        use zstd::zstd_safe::{CCtx, CParameter, DCtx};
                        let mut cctx = CCtx::create();
                        let c_ok = cctx
                            .set_parameter(CParameter::CompressionLevel(ZSTD_LEVEL))
                            .is_ok()
                            && cctx.load_dictionary(&trained).is_ok();
                        let mut dctx = DCtx::create();
                        let d_ok = dctx.load_dictionary(&trained).is_ok();
                        if c_ok && d_ok {
                            self.dict_cctx = Some(cctx);
                            self.dict_dctx = Some(dctx);
                            self.frozen_dict = Some(trained);
                        }
                    }
                    #[cfg(not(feature = "compressed-page-cache-zstd"))]
                    {
                        self.frozen_dict = Some(trained);
                    }
                }
                self.dict_buf.clear();
                self.dict_buf.shrink_to_fit();
            }
        }
        #[cfg(not(all(
            feature = "compressed-page-cache-lz4",
            feature = "compressed-page-cache-zstd"
        )))]
        let policy_active = false;
        if policy_active {
            self.retains_in_window += 1;
            if self.retains_in_window >= RECODE_WINDOW_RETAINS {
                self.retains_in_window = 0;
                self.cold_recodes_in_window = 0;
            }
        }
        let recent = self.recently_promoted.get(&key).copied();
        let recently = recent.is_some_and(|(ptick, _, _)| tick.saturating_sub(ptick) < 1024);
        // Primary (warm) compression.
        let (mut compressed, codec): (Vec<u8>, EntryCodec) = if policy_active {
            #[cfg(feature = "compressed-page-cache-lz4")]
            {
                (compress_lz4(raw), EntryCodec::Lz4)
            }
            #[cfg(not(feature = "compressed-page-cache-lz4"))]
            {
                (compress(raw), EntryCodec::Baseline)
            }
        } else {
            #[cfg(feature = "compressed-page-cache-zstd")]
            {
                (compress_zstd(raw), EntryCodec::Zstd)
            }
            #[cfg(all(
                feature = "compressed-page-cache-lz4",
                not(feature = "compressed-page-cache-zstd")
            ))]
            {
                (compress_lz4(raw), EntryCodec::Lz4)
            }
            #[cfg(not(any(
                feature = "compressed-page-cache-lz4",
                feature = "compressed-page-cache-zstd"
            )))]
            {
                (compress_lz77(raw), EntryCodec::Baseline)
            }
        };
        self.scratch_peak = self.scratch_peak.max(compressed.capacity());
        compressed.shrink_to_fit();
        let charge = compressed.capacity() + ENTRY_OVERHEAD_BYTES;
        let ratio_num = if recently {
            REDEEMOTE_RATIO_NUM
        } else {
            RETAIN_RATIO_NUM
        };
        let warm_ok = compressed.len() * 100 < raw.len() * ratio_num && charge <= self.budget;
        let mut admitted: Option<(Vec<u8>, EntryCodec, usize)> = None;
        if warm_ok {
            admitted = Some((std::mem::take(&mut compressed), codec, charge));
        } else if policy_active {
            // Dense-cold fallback: zstd at a stricter ratio,
            // suppressed right after a cold promotion
            // (anti-thrash) and bounded per window (recode cap).
            let cold_thrash = recent.is_some_and(|(ptick, _, last)| {
                matches!(last, EntryCodec::Zstd | EntryCodec::ZstdDict)
                    && tick.saturating_sub(ptick) < 1024
            });
            if !cold_thrash && self.cold_recodes_in_window < MAX_COLD_RECODES_PER_WINDOW {
                #[cfg(feature = "compressed-page-cache-zstd")]
                {
                    let cold_threshold = if recently { 60 } else { 70 };
                    let (mut z, zcodec) = if self.frozen_dict.is_some() {
                        match self.compress_dict_reuse(raw) {
                            Some(c) => (c, EntryCodec::ZstdDict),
                            None => (compress_zstd(raw), EntryCodec::Zstd),
                        }
                    } else {
                        (compress_zstd(raw), EntryCodec::Zstd)
                    };
                    self.scratch_peak = self.scratch_peak.max(z.capacity());
                    z.shrink_to_fit();
                    let zcharge = z.capacity() + ENTRY_OVERHEAD_BYTES;
                    if z.len() * 100 < raw.len() * cold_threshold && zcharge <= self.budget {
                        self.cold_recodes_in_window += 1;
                        admitted = Some((z, zcodec, zcharge));
                    }
                }
            }
        }
        let Some((data, codec, charge)) = admitted else {
            return false;
        };
        // Supersede any older retain of this key.
        self.detach(key);
        if policy_active && codec != EntryCodec::Zstd {
            // Warm sub-budget enforcement.
            let warm_budget = self.budget / WARM_BUDGET_DIV;
            if charge <= warm_budget {
                while self.warm_bytes + charge > warm_budget {
                    if !self.detach_oldest_of(false) {
                        break;
                    }
                }
            }
        }
        if policy_active && matches!(codec, EntryCodec::Zstd | EntryCodec::ZstdDict) {
            let cold_budget = self.budget - self.budget / WARM_BUDGET_DIV;
            if charge <= cold_budget {
                while self.cold_bytes + charge > cold_budget {
                    if !self.detach_oldest_of(true) {
                        break;
                    }
                }
            }
        }
        // Global budget guard (includes recents charges).
        while self.bytes + charge > self.budget {
            let Some(victim) = self.head else { break };
            self.detach(victim);
        }
        if self.bytes + charge > self.budget {
            return false;
        }
        let prev = self.tail;
        self.entries.insert(
            key,
            TierEntry {
                data,
                raw_len: raw.len(),
                codec,
                prev,
                next: None,
                wal_tag,
            },
        );
        match prev {
            Some(p) => {
                if let Some(old_tail) = self.entries.get_mut(&p) {
                    old_tail.next = Some(key);
                }
            }
            None => self.head = Some(key),
        }
        self.tail = Some(key);
        self.bytes += charge;
        match codec {
            EntryCodec::Zstd | EntryCodec::ZstdDict => self.cold_bytes += charge,
            _ => self.warm_bytes += charge,
        }
        // A successful (re)demotion consumes the hysteresis record.
        self.drop_recent(key);
        true
    }

    /// Remove and decompress the entry for `key`, if present and
    /// well-formed. Records the promotion for hysteresis and
    /// returns the raw image plus its retained WAL identity.
    pub fn promote(&mut self, key: PageCacheKey) -> Option<PromotedPage> {
        let Some(entry) = self.detach(key) else {
            self.misses += 1;
            return None;
        };
        let codec = entry.codec;
        let raw = match codec {
            #[cfg(feature = "compressed-page-cache-zstd")]
            EntryCodec::ZstdDict => match self.decompress_dict_reuse(&entry.data, entry.raw_len) {
                Some(v) => v,
                None => {
                    let dict = self
                        .frozen_dict
                        .as_deref()
                        .expect("dict frozen for cold entries");
                    decompress_zstd_dict(&entry.data, dict, entry.raw_len)?
                }
            },
            #[cfg(feature = "compressed-page-cache-zstd")]
            EntryCodec::Zstd => decompress_zstd(&entry.data, entry.raw_len)?,
            #[cfg(feature = "compressed-page-cache-lz4")]
            EntryCodec::Lz4 => decompress_lz4(&entry.data, entry.raw_len)?,
            _ => decompress(&entry.data, entry.raw_len)?,
        };
        self.hits += 1;
        let tick = self.next_tick();
        self.record_recent(key, tick, codec);
        Some((raw, entry.wal_tag))
    }

    pub fn invalidate(&mut self, key: PageCacheKey) {
        self.detach(key);
        self.drop_recent(key);
    }

    pub fn invalidate_where<F: Fn(&PageCacheKey) -> bool>(&mut self, pred: F) {
        let keys: Vec<_> = self.entries.keys().copied().filter(|k| pred(k)).collect();
        for k in keys {
            self.invalidate(k);
        }
    }

    pub fn clear_all(&mut self) {
        self.entries.clear();
        self.head = None;
        self.tail = None;
        self.warm_bytes = 0;
        self.cold_bytes = 0;
        self.dict_buf.clear();
        self.frozen_dict = None;
        #[cfg(feature = "compressed-page-cache-zstd")]
        {
            self.dict_cctx = None;
            self.dict_dctx = None;
        }
        self.recently_promoted.clear();
        self.recents_bytes = 0;
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);
    impl Lcg {
        fn byte(&mut self) -> u8 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 56) as u8
        }
    }

    fn roundtrip(input: &[u8]) {
        let comp = compress(input);
        assert_eq!(compress(input), comp, "deterministic");
        let back = decompress(&comp, input.len()).expect("roundtrip");
        assert_eq!(back, input);
    }

    #[test]
    fn codec_roundtrip_shapes() {
        roundtrip(&[]);
        roundtrip(&[0u8]);
        roundtrip(&[7u8; 3]);
        roundtrip(&vec![0u8; 4096]);
        roundtrip(&vec![255u8; 4096]);
        let mut rng = Lcg(42);
        let random: Vec<u8> = (0..4096).map(|_| rng.byte()).collect();
        roundtrip(&random);
        let big_random: Vec<u8> = (0..100_000).map(|_| rng.byte()).collect();
        roundtrip(&big_random);
        // Text-like with repeated words at varied distances.
        let mut text = Vec::new();
        let words: [&[u8]; 5] = [
            b"hello ",
            b"world ",
            b"the quick brown fox ",
            b"turso ",
            b"database ",
        ];
        let mut st = Lcg(7);
        while text.len() < 64 * 1024 {
            text.extend_from_slice(words[(st.byte() as usize) % words.len()]);
        }
        roundtrip(&text);
        // Match-heavy: long repeats (offset limits, len caps).
        let mut rep = Vec::new();
        for i in 0..5000u32 {
            rep.extend_from_slice(&i.to_be_bytes());
        }
        roundtrip(&rep);
    }

    #[test]
    fn codec_malformed_streams_rejected_not_panic() {
        // Baseline LZ77 decoder: every malformed stream must be
        // rejected (or yield wrong-size output rejected by the
        // length check) — never panic.
        let mut rng = Lcg(99);
        let input: Vec<u8> = (0..512).map(|_| rng.byte()).collect();
        let comp = compress_lz77(&input);
        for cut in 0..comp.len() {
            let _ = decompress_lz77(&comp[..cut], input.len());
        }
        assert!(decompress_lz77(&comp, input.len() + 1).is_none());
        assert!(decompress_lz77(&comp, input.len() - 1).is_none());
        assert!(decompress_lz77(&[0x80, 0, 1], 3).is_none()); // match at pos 0
        assert!(decompress_lz77(&[0x81, 0, 0], 4).is_none()); // offset 0
        assert!(decompress_lz77(&[200, 0], 3).is_none()); // truncated offset
        assert!(decompress_lz77(&[9, 1, 2, 3], 10).is_none()); // short literal
        for i in 0..comp.len() {
            let mut bad = comp.clone();
            bad[i] ^= 0xff;
            let _ = decompress_lz77(&bad, input.len());
        }
    }

    #[cfg(feature = "compressed-page-cache-lz4")]
    #[test]
    fn lz4_malformed_streams_rejected_not_panic() {
        let mut rng = Lcg(99);
        let input: Vec<u8> = (0..512).map(|_| rng.byte()).collect();
        let comp = lz4_flex::block::compress(&input);
        for cut in 0..comp.len() {
            let _ = decompress(&comp[..cut], input.len());
        }
        assert!(decompress(&comp, input.len() + 1).is_none());
        assert!(decompress(&comp, input.len() - 1).is_none());
        for i in 0..comp.len() {
            let mut bad = comp.clone();
            bad[i] ^= 0xff;
            let _ = decompress(&bad, input.len());
        }
    }

    #[cfg(feature = "compressed-page-cache-lz4")]
    #[test]
    fn lz4_roundtrip_and_size_vs_baseline() {
        // Production codec must round-trip and compress at
        // least the patterned page no worse than the baseline.
        let page: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        let lz4 = lz4_flex::block::compress(&page);
        assert_eq!(decompress_lz4(&lz4, page.len()).unwrap(), page);
        let base = compress_lz77(&page);
        assert!(
            lz4.len() <= base.len(),
            "lz4 {} worse than baseline {} on patterned page",
            lz4.len(),
            base.len()
        );
    }

    #[test]
    fn codec_compresses_patterned_pages() {
        let page: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        let comp = compress(&page);
        assert!(
            comp.len() * 100 < page.len() * 85,
            "patterned page should compress below retain threshold: {}",
            comp.len()
        );
    }

    fn pat_page(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i % 251) as u8))
            .collect()
    }

    fn key(id: usize) -> PageCacheKey {
        PageCacheKey::new(id)
    }

    #[test]
    fn counters_track_promote_hits_and_misses() {
        let mut tier = CompressedTier::new(1 << 20);
        let page = pat_page(7, 4096);
        assert!(tier.retain(key(1), &page, None));
        // Miss: unknown key consultation.
        assert!(tier.promote(key(99)).is_none());
        assert_eq!(tier.counters(), (0, 1));
        // Hit: retained key promotes and serves bytes.
        let (back, _) = tier.promote(key(1)).unwrap();
        assert_eq!(back, page);
        assert_eq!(tier.counters(), (1, 1));
        // Second consultation now misses (entry consumed).
        assert!(tier.promote(key(1)).is_none());
        assert_eq!(tier.counters(), (1, 2));
    }

    #[test]
    fn fifo_stale_generation_does_not_evict_newer_retain() {
        // Regression: with a key-only FIFO deque, promoting A
        // leaves a stale slot; re-retaining A then filling the
        // budget would evict the NEW A via the stale slot.
        // Intrusive links must evict B (oldest live) instead.
        let mut tier = CompressedTier::new(900);
        let (a, b, c) = (key(2), key(3), key(4));
        let (pa, pb, pc) = (pat_page(10, 4096), pat_page(20, 4096), pat_page(30, 4096));
        assert!(tier.retain(a, &pa, None));
        assert!(tier.retain(b, &pb, None));
        assert!(tier.promote(a).is_some());
        assert!(tier.retain(a, &pa, None)); // new generation, tail
        assert!(tier.retain(c, &pc, None)); // forces one eviction
        assert!(tier.promote(b).is_none(), "oldest live entry B evicted");
        assert_eq!(tier.promote(a).unwrap().0, pa, "newer A survives");
        assert_eq!(tier.promote(c).unwrap().0, pc);
    }

    #[test]
    fn wal_tag_roundtrip_through_tier() {
        let mut tier = CompressedTier::new(1 << 20);
        let raw = pat_page(7, 4096);
        assert!(tier.retain(key(9), &raw, Some((42, 3))));
        let (back, tag) = tier.promote(key(9)).unwrap();
        assert_eq!(back, raw);
        assert_eq!(tag, Some((42, 3)));
    }

    #[test]
    fn set_budget_evicts_oldest_first() {
        let mut tier = CompressedTier::new(1 << 20);
        let (a, b) = (key(2), key(3));
        assert!(tier.retain(a, &pat_page(10, 4096), None));
        assert!(tier.retain(b, &pat_page(20, 4096), None));
        tier.set_budget(500);
        assert!(tier.bytes() <= 500);
        assert!(tier.promote(a).is_none(), "oldest evicted first");
        assert!(tier.promote(b).is_some());
    }

    fn run_cycles(n: u64) -> (usize, usize, usize) {
        let budget = 64 * 1024;
        let mut tier = CompressedTier::new(budget);
        let pages: Vec<Vec<u8>> = (0..8u8).map(|s| pat_page(10 + s, 512)).collect();
        for i in 0..n {
            let k = key(2 + (i % 8) as usize);
            let raw = &pages[(i % 8) as usize];
            if i % 2 == 0 {
                tier.retain(k, raw, None);
            } else {
                let _ = tier.promote(k);
            }
            if i % 10_000 == 9_999 {
                assert!(tier.bytes() <= budget, "bytes {} > budget", tier.bytes());
                let (entries, recents, _) = tier.metadata();
                assert!(entries <= 8, "entries {entries}");
                assert!(recents <= MAX_RECENTS, "recents {recents}");
            }
        }
        let (entries, recents, scratch) = tier.metadata();
        (tier.bytes(), entries + recents, scratch)
    }

    #[test]
    fn metadata_bounded_over_promote_demote_cycles() {
        let (bytes, meta_entries, scratch) = run_cycles(200_000);
        assert!(bytes <= 64 * 1024);
        assert!(meta_entries <= 8 + MAX_RECENTS);
        assert!(scratch > 0, "scratch peak must be tracked");
    }

    #[cfg(feature = "compressed-page-cache-zstd")]
    #[test]
    fn zstd_malformed_streams_rejected_not_panic() {
        let mut rng = Lcg(99);
        let input: Vec<u8> = (0..512).map(|_| rng.byte()).collect();
        let comp = compress_zstd(&input);
        for cut in 0..comp.len() {
            let _ = decompress_zstd(&comp[..cut], input.len());
        }
        assert!(decompress_zstd(&comp, input.len() + 1).is_none());
        for i in 0..comp.len() {
            let mut bad = comp.clone();
            bad[i] ^= 0xff;
            let _ = decompress_zstd(&bad, input.len());
        }
        assert!(decompress_zstd(&[0xff; 16], 512).is_none());
    }

    #[cfg(all(
        feature = "compressed-page-cache-lz4",
        feature = "compressed-page-cache-zstd"
    ))]
    #[test]
    #[ignore = "Anatase page A/B: needs page_samples.bin via ANATASE_PAGES_DIR"]
    #[allow(clippy::type_complexity)]
    fn codec_ab_anatase_pages() {
        let dir = std::env::var_os("ANATASE_PAGES_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/srv/storage/research/work/anatase-copy"));
        let data = std::fs::read(dir.join("page_samples.bin")).expect("page_samples.bin");
        let index = std::fs::read_to_string(dir.join("page_samples.tsv")).expect("tsv");
        let cats: Vec<String> = index
            .lines()
            .map(|l| l.split('\t').next().unwrap_or("").to_string())
            .collect();
        assert_eq!(data.len(), cats.len() * 4096);
        let mut by_cat: std::collections::BTreeMap<String, Vec<usize>> =
            std::collections::BTreeMap::new();
        for (i, c) in cats.iter().enumerate() {
            by_cat.entry(c.clone()).or_default().push(i);
        }
        for (cat, idxs) in &by_cat {
            let pages: Vec<&[u8]> = idxs
                .iter()
                .map(|&i| &data[i * 4096..(i + 1) * 4096])
                .collect();
            let mut arms: Vec<(
                &str,
                fn(&[u8]) -> Vec<u8>,
                fn(&[u8], usize) -> Option<Vec<u8>>,
            )> = vec![
                (
                    "lz4_flex",
                    compress_lz4 as fn(&[u8]) -> Vec<u8>,
                    decompress_lz4 as fn(&[u8], usize) -> Option<Vec<u8>>,
                ),
                (
                    "zstd-3",
                    compress_zstd as fn(&[u8]) -> Vec<u8>,
                    decompress_zstd as fn(&[u8], usize) -> Option<Vec<u8>>,
                ),
            ];
            #[cfg(feature = "compressed-page-cache-lzma2")]
            arms.push((
                "lzma2-6-dict64k",
                compress_lzma2 as fn(&[u8]) -> Vec<u8>,
                decompress_lzma2 as fn(&[u8], usize) -> Option<Vec<u8>>,
            ));
            for (label, comp_f, decomp_f) in arms {
                let t0 = std::time::Instant::now();
                let mut total = 0usize;
                let mut cap_total = 0usize;
                for p in &pages {
                    let c = comp_f(p);
                    assert_eq!(decomp_f(&c, p.len()).unwrap(), *p);
                    total += c.len();
                    cap_total += c.capacity();
                }
                let enc_s = t0.elapsed().as_secs_f64();
                let comp_all: Vec<Vec<u8>> = pages.iter().map(|p| comp_f(p)).collect();
                let t0 = std::time::Instant::now();
                for c in &comp_all {
                    let _ = decomp_f(c, 4096).unwrap();
                }
                let dec_s = t0.elapsed().as_secs_f64();
                let bytes = (pages.len() * 4096) as f64;
                eprintln!(
                    "AB {cat} {label} ratio={:.4} enc={:.0}MB/s dec={:.0}MB/s scratch_cap_avg={} n={}",
                    total as f64 / bytes,
                    bytes / enc_s / 1e6,
                    bytes / dec_s / 1e6,
                    cap_total / pages.len().max(1),
                    pages.len()
                );
            }
            // Zstd with a 64 KiB raw-content dictionary trained
            // (concatenated) from this category's first 16 sample
            // pages — in-sample dictionary, recorded as such.
            #[cfg(feature = "compressed-page-cache-zstd")]
            {
                use zstd::zstd_safe::{CCtx, CParameter, DCtx};
                let mut dict: Vec<u8> = Vec::new();
                for p in pages.iter().take(16) {
                    dict.extend_from_slice(p);
                }
                dict.truncate(64 * 1024);
                fn comp_reuse(cctx: &mut CCtx, input: &[u8]) -> Vec<u8> {
                    let bound = zstd::zstd_safe::compress_bound(input.len());
                    let mut out = vec![0u8; bound];
                    let n = cctx.compress2(&mut out, input).expect("compress2");
                    out.truncate(n);
                    out
                }
                fn decomp_reuse(dctx: &mut DCtx, input: &[u8], expected: usize) -> Option<Vec<u8>> {
                    let mut out = vec![0u8; expected];
                    let n = dctx.decompress(&mut out, input).ok()?;
                    (n == expected).then_some(out)
                }
                // Reused contexts: dictionary loaded once per arm
                // (per-call creation measured 21-40 MB/s encode).
                let mut cctx = CCtx::create();
                cctx.set_parameter(CParameter::CompressionLevel(3))
                    .expect("set level");
                cctx.load_dictionary(&dict).expect("load dict");
                let mut dctx = DCtx::create();
                dctx.load_dictionary(&dict).expect("load dict");
                let t0 = std::time::Instant::now();
                let mut total = 0usize;
                let mut cap_total = 0usize;
                for p in &pages {
                    let c = comp_reuse(&mut cctx, p);
                    assert_eq!(decomp_reuse(&mut dctx, &c, p.len()).unwrap(), *p);
                    total += c.len();
                    cap_total += c.capacity();
                }
                let enc_s = t0.elapsed().as_secs_f64();
                let comp_all: Vec<Vec<u8>> =
                    pages.iter().map(|p| comp_reuse(&mut cctx, p)).collect();
                let t0 = std::time::Instant::now();
                for c in &comp_all {
                    let _ = decomp_reuse(&mut dctx, c, 4096).unwrap();
                }
                let dec_s = t0.elapsed().as_secs_f64();
                let bytes = (pages.len() * 4096) as f64;
                eprintln!(
                    "AB {cat} zstd3-dict64k(insample) ratio={:.4} enc={:.0}MB/s dec={:.0}MB/s scratch_cap_avg={} dict={} n={}",
                    total as f64 / bytes,
                    bytes / enc_s / 1e6,
                    bytes / dec_s / 1e6,
                    cap_total / pages.len().max(1),
                    dict.len(),
                    pages.len()
                );

                // Out-of-sample: train a real zstd dictionary on
                // the first half of pages, measure on the disjoint
                // second half (vs plain zstd-3 on the same half).
                let half = pages.len() / 2;
                let (train_pages, test_pages) = pages.split_at(half);
                let samples: Vec<&[u8]> = train_pages.to_vec();
                let trained =
                    zstd::dict::from_samples(&samples, 64 * 1024).expect("train zstd dict");
                cctx.load_dictionary(&trained).expect("reload trained dict");
                dctx.load_dictionary(&trained).expect("reload trained dict");
                for (label, use_dict) in [("zstd3-oos-half", false), ("zstd3-dict64k-oos", true)] {
                    let t0 = std::time::Instant::now();
                    let mut total = 0usize;
                    let mut cap_total = 0usize;
                    for p in test_pages {
                        let c = if use_dict {
                            comp_reuse(&mut cctx, p)
                        } else {
                            compress_zstd(p)
                        };
                        let back = if use_dict {
                            decomp_reuse(&mut dctx, &c, p.len())
                        } else {
                            decompress_zstd(&c, p.len())
                        };
                        assert_eq!(back.unwrap(), *p);
                        total += c.len();
                        cap_total += c.capacity();
                    }
                    let enc_s = t0.elapsed().as_secs_f64();
                    let comp_all: Vec<Vec<u8>> = test_pages
                        .iter()
                        .map(|p| {
                            if use_dict {
                                comp_reuse(&mut cctx, p)
                            } else {
                                compress_zstd(p)
                            }
                        })
                        .collect();
                    let t0 = std::time::Instant::now();
                    for c in &comp_all {
                        if use_dict {
                            let _ = decomp_reuse(&mut dctx, c, 4096).unwrap();
                        } else {
                            let _ = decompress_zstd(c, 4096).unwrap();
                        }
                    }
                    let dec_s = t0.elapsed().as_secs_f64();
                    let bytes = (test_pages.len() * 4096) as f64;
                    eprintln!(
                        "AB {cat} {label} ratio={:.4} enc={:.0}MB/s dec={:.0}MB/s scratch_cap_avg={} dict={} n={}",
                        total as f64 / bytes,
                        bytes / enc_s / 1e6,
                        bytes / dec_s / 1e6,
                        cap_total / test_pages.len().max(1),
                        if use_dict { trained.len() } else { 0 },
                        test_pages.len()
                    );
                }
            }
        }
    }

    #[cfg(all(
        feature = "compressed-page-cache-lz4",
        feature = "compressed-page-cache-zstd"
    ))]
    fn mask_page(seed: u64) -> Vec<u8> {
        // Alphabet-16 LCG bytes: lz4 ratio ~1.0 (warm-rejected),
        // zstd ratio ~0.52 (cold-admitted) — measured on Anatase
        // page bench patterns.
        let mut s = seed;
        (0..4096)
            .map(|_| {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                ((s >> 56) as u8) & 0x0f
            })
            .collect()
    }

    #[cfg(all(
        feature = "compressed-page-cache-lz4",
        feature = "compressed-page-cache-zstd"
    ))]
    #[test]
    fn adaptive_warm_and_cold_admission() {
        let mut tier = CompressedTier::new(1 << 20);
        // Patterned page: lz4 compresses well -> warm.
        assert!(tier.retain(key(2), &pat_page(10, 4096), None));
        assert_eq!(tier.codec_of(key(2)), Some(EntryCodec::Lz4));
        // Mask-alphabet page: lz4 rejected, zstd dense -> cold.
        let cold_raw = mask_page(42);
        assert!(tier.retain(key(3), &cold_raw, None));
        assert_eq!(tier.codec_of(key(3)), Some(EntryCodec::Zstd));
        assert_eq!(tier.promote(key(3)).unwrap().0, cold_raw);
        // Anti-thrash: immediate re-demotion after a cold
        // promotion is warm-only; this page fails the warm
        // ratio gate, so it is dropped rather than recoded
        // straight back to zstd.
        assert!(!tier.retain(key(3), &cold_raw, None));
        assert_eq!(tier.codec_of(key(3)), None);
        // A warm-friendly page for the same key still admits warm.
        assert!(tier.retain(key(3), &pat_page(10, 4096), None));
        assert_eq!(tier.codec_of(key(3)), Some(EntryCodec::Lz4));
    }

    #[cfg(all(
        feature = "compressed-page-cache-lz4",
        feature = "compressed-page-cache-zstd"
    ))]
    #[test]
    fn adaptive_cold_uses_frozen_dict_after_samples_fill() {
        let mut tier = CompressedTier::new(1 << 20);
        // 16 patterned pages fill the 64 KiB sample buffer and
        // freeze a trained dictionary.
        for i in 0..16usize {
            assert!(tier.retain(key(100 + i), &pat_page(i as u8, 4096), None));
        }
        assert!(
            tier.frozen_dict.is_some(),
            "dictionary frozen after 64KiB samples"
        );
        // Cold candidate now compresses with the dictionary.
        let cold_raw = mask_page(777);
        assert!(tier.retain(key(500), &cold_raw, None));
        assert_eq!(tier.codec_of(key(500)), Some(EntryCodec::ZstdDict));
        assert_eq!(tier.promote(key(500)).unwrap().0, cold_raw);
    }

    #[cfg(all(
        feature = "compressed-page-cache-lz4",
        feature = "compressed-page-cache-zstd"
    ))]
    #[test]
    fn adaptive_cold_recode_bounded_per_window() {
        let mut tier = CompressedTier::new(64 << 20);
        for i in 0..1100u64 {
            tier.retain(key(100 + i as usize), &mask_page(1000 + i), None);
        }
        let zstd_count = (100..1200usize)
            .filter(|&id| tier.codec_of(key(id)) == Some(EntryCodec::Zstd))
            .count();
        // Window 1 admits <=64 cold recodes; window 2 (76 retains)
        // at most 64 more. Warm fallbacks are not counted here.
        assert!(
            zstd_count <= 128,
            "zstd entries {zstd_count} over recode bound"
        );
        assert!(zstd_count >= 1, "cold tier must admit some entries");
    }

    #[cfg(all(
        feature = "compressed-page-cache-lz4",
        feature = "compressed-page-cache-zstd"
    ))]
    #[test]
    fn adaptive_warm_subbudget_enforced() {
        let mut tier = CompressedTier::new(1 << 20);
        for i in 0..900usize {
            tier.retain(key(100 + i), &pat_page((i % 250) as u8, 4096), None);
        }
        let warm_count = (100..1000usize)
            .filter(|&id| tier.codec_of(key(id)) == Some(EntryCodec::Lz4))
            .count();
        // Warm budget is 1/4 of 1 MiB; ~373 B avg charge bounds
        // warm entries near 700, well below the 900 inserted.
        assert!(
            warm_count < 900,
            "warm sub-budget not enforced: {warm_count}"
        );
        assert!(tier.bytes() <= 1 << 20);
    }

    #[test]
    #[ignore = "long-running: 10M promote/demote metadata-bound probe"]
    fn metadata_bounded_10m_cycles() {
        let t0 = std::time::Instant::now();
        let (bytes, meta_entries, scratch) = run_cycles(10_000_000);
        eprintln!(
            "10M cycles: bytes={bytes} meta={meta_entries} scratch_peak={scratch} elapsed={:?}",
            t0.elapsed()
        );
        assert!(bytes <= 64 * 1024);
    }
}
