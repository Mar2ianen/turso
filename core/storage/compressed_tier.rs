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

use crate::alloc::{Vec, VecDeque};
use rustc_hash::FxHashMap as HashMap;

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

/// Compress with the configured codec: `lz4_flex` when
/// feature `compressed-page-cache-lz4` is on, the LZ77
/// baseline otherwise.
pub fn compress(input: &[u8]) -> Vec<u8> {
    #[cfg(feature = "compressed-page-cache-lz4")]
    {
        lz4_flex::block::compress(input)
    }
    #[cfg(not(feature = "compressed-page-cache-lz4"))]
    {
        compress_lz77(input)
    }
}

/// Decompress with the configured codec; the output must be
/// exactly `expected` bytes or the result is `None`.
pub fn decompress(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    #[cfg(feature = "compressed-page-cache-lz4")]
    {
        let out = lz4_flex::block::decompress(input, expected).ok()?;
        (out.len() == expected).then_some(out)
    }
    #[cfg(not(feature = "compressed-page-cache-lz4"))]
    {
        decompress_lz77(input, expected)
    }
}

struct TierEntry {
    data: Vec<u8>,
    raw_len: usize,
}

/// Per-entry accounting overhead (HashMap slot + allocator
/// rounding) charged against the budget on top of the buffer
/// capacity, so `bytes()` is an honest memory figure.
const ENTRY_OVERHEAD_BYTES: usize = 64;

fn charged(data: &Vec<u8>) -> usize {
    data.capacity() + ENTRY_OVERHEAD_BYTES
}

/// Bounded compressed-page store. `bytes` tracks the sum of
/// compressed entry sizes against `budget`.
pub struct CompressedTier {
    budget: usize,
    bytes: usize,
    entries: HashMap<crate::storage::page_cache::PageCacheKey, TierEntry>,
    /// FIFO insertion order for budget eviction (front = oldest
    /// retain; promotions remove their entry). Stale slots (keys
    /// since invalidated/promoted) are skipped lazily.
    order: VecDeque<crate::storage::page_cache::PageCacheKey>,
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
            order: VecDeque::new(),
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
    /// gate (with hysteresis) and budget enforcement (FIFO
    /// eviction of oldest-retained entries). Budget accounting
    /// charges each entry's post-shrink buffer capacity plus a
    /// fixed overhead, never the logical length alone.
    pub fn retain(&mut self, key: crate::storage::page_cache::PageCacheKey, raw: &[u8]) -> bool {
        if raw.is_empty() || self.budget == 0 {
            return false;
        }
        let tick = self.next_tick();
        let mut compressed = compress(raw);
        // Honest accounting: shrink first, then charge the true
        // buffer capacity (plus per-entry overhead), never len.
        compressed.shrink_to_fit();
        let charge = charged(&compressed);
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
        if charge > self.budget {
            return false;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.bytes -= charged(&old.data);
        }
        // Evict oldest-retained entries (FIFO) until the new one fits.
        while self.bytes + charge > self.budget {
            let Some(victim) = self.order.pop_front() else {
                break;
            };
            if let Some(ev) = self.entries.remove(&victim) {
                self.bytes -= charged(&ev.data);
            }
        }
        if self.bytes + charge > self.budget {
            return false;
        }
        self.bytes += charge;
        self.order.push_back(key);
        self.entries.insert(
            key,
            TierEntry {
                data: compressed,
                raw_len: raw.len(),
            },
        );
        true
    }

    /// Remove and decompress the entry for `key`, if present and
    /// well-formed. Records the promotion for hysteresis.
    pub fn promote(&mut self, key: crate::storage::page_cache::PageCacheKey) -> Option<Vec<u8>> {
        let entry = self.entries.remove(&key)?;
        self.bytes -= charged(&entry.data);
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
            self.bytes -= charged(&old.data);
        }
    }

    pub fn invalidate_where<F: Fn(&crate::storage::page_cache::PageCacheKey) -> bool>(
        &mut self,
        pred: F,
    ) {
        let keys: Vec<_> = self.entries.keys().copied().filter(|k| pred(k)).collect();
        for k in keys {
            self.invalidate(k);
        }
    }

    pub fn clear_all(&mut self) {
        self.entries.clear();
        self.order.clear();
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
        assert_eq!(decompress(&lz4, page.len()).unwrap(), page);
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
}
