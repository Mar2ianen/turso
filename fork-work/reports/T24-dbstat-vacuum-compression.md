# T24 — DB size attribution, VACUUM/FTS residue, text compression, dbstat

Status: REVIEW (attribution + experiments done; dbstat IMPLEMENTED and differentially verified; FTS-build residue fix pending)
Branch/worktree: analysis on copies; implementation slice pending (`t24-dbstat` worktree to create)
Hardware: station Ryzen 5600X only. Originals untouched (read-only copies on /srv/storage, SHA256 recorded).

## Anatase size attribution (copy of turso-main-full-ru/messages.db)

Schema: `messages(id INTEGER PRIMARY KEY, chat_id INTEGER, text TEXT)` +
FTS index `messages_ru_stem_fts` (ru_stem tokenizer). 2,260,410 rows,
8 chats. No vector column in this copy. File 384,892,928 B,
page_size 4096, page_count 93,968, freelist 22,085 pages (90.4 MB, 23.5%),
WAL 0 B. Original SHA256
`b09009f261d1f0aa1a237c459ad3c1c873d5b3c3f74b79a4558c2b745aaaac5f7b`
(recorded before copying; stock SQLite 3.55 cannot parse the Turso
FTS schema — all measurements via integration tursodb on the copy).

| Component | Pages | MB | Basis |
|---|---|---|---|
| Freelist (original file) | 22,085 | 90.4 | PRAGMA freelist_count |
| messages table (live) | 49,147 | 201.3 | fresh-build (no FTS) page_count, freelist 0 |
| FTS index (live) | 22,669 | 92.8 | DROP INDEX freelist delta (44,821−22,085 pg) |
| Used total | 71,816 | 294.1 | 49,147 + 22,669 (fresh2: 88,054 − 16,238) |

Text payload inside the table: 152,105,885 B UTF-8 (145.1 MiB),
avg 67.3 B/row (LENGTH() counts chars: 89,052,317 chars, avg 39.4);
140,317 empty texts; p50 35 B, p90 130 B, p99 598 B, max 8192 B.
Remainder of table pages (~49 MB): rowids, chat_id, record headers,
cell pointers, internal pages, slack.

## VACUUM investigation (hypothesis checked, reframed)

Post-VACUUM (--experimental-vacuum --experimental-index-method):
page_count 88,054, freelist 16,242 (66.5 MB), file length ==
page_count × 4096 exactly. Fresh rebuild of the same rows + FTS
index: 88,054 / 16,238 — identical. Fresh rebuild WITHOUT the FTS
index: 49,147 pages, freelist 0.

Conclusion: VACUUM works — it reclaimed the 5,843 stale pages
(23.9 MB) beyond structural residue. The remaining 16,238 freelist
pages (66.5 MB) are FTS-index-build residue: CREATE INDEX allocates
38,907 pages growth but only 22,669 stay live; the rest is freed
during the build and never reused or trimmed, in fresh builds and
after VACUUM alike (VACUUM copies live pages; the FTS rebuild inside
VACUUM reproduces the same residue). Optimization candidate: reuse
freed pages during FTS build / return them at build end. This is
independent of TurboQuant; upstream-PR candidate pending owner
permission (fork contract: no upstream PR without explicit permission).

Comparison (2026-12-13): stock SQLite FTS5 on a 200k-row fixture
leaves 195 freelist pages on 2,845 pages of index growth (6.9%);
Turso's FTS index-method build leaves 41.6% — a Turso-side build
inefficiency, not inherited behavior.

Mechanism (confirmed by experiments): population flushes a
tantivy segment every `BATCH_COMMIT_SIZE` (1000) documents into
the backing btree; the statement-commit auto-merge then rewrites
them as one segment. The file grows to the *unmerged* peak during
population; the merge frees the superseded pages only after that
peak is reached, and the file never shrinks below it. Residue =
peak − merged-live ≈ segment-overhead duplication. Verified:
`PRAGMA fts_merge_threshold=0` build ⇒ freelist 0 at the same
page_count (peak = live unmerged); VACUUM does not help (rebuilds
the index the same way, residue reproduces).

Fix (cc7d9eeeb8, merged integration): `BATCH_COMMIT_SIZE`
1000 → 16384 in `core/index_method/fts/mod.rs`. Fewer, larger
population segments ⇒ peak ≈ live. Measured on the 200k-row
fixture: page_count 6247 → 5368, freelist 486 → 0, MATCH query
counts identical before/after, FTS unit tests 34/34 green
(full lib suite: 2069 passed, 1 pre-existing WAL failure also
present on base integration). Crash test: SIGKILL mid-CREATE
INDEX (1M-row fixture, 164 MB WAL) reopens clean — integrity
ok, index build rolled back atomically, freelist 0. Remaining
gap vs SQLite-class builds would need merge-as-you-go during
population (peak still includes final-merge working set);
16384 was the best of {1000, 16384, 65536} measured (5368 vs
6247/5427 pages). Upstream PR only with owner permission.

**Full-Anatase verification (`2026-12-14`, raw in
`raw/T24/fts16384-*.log` + scripts).** On a copy of the full
368 MiB / 93,968-page / 2,260,410-row Anatase DB: DROP+CREATE
FTS index with batch 16384 took **19.1 s wall, ~419 MiB peak
child RSS**; page_count unchanged (93,968 — rebuild reuses
freelist), live FTS pages (dbstat) 22,736 → **17,129**
(−24.6% vs the shipped index built pre-fix), freelist
22,085 → 27,692 (the difference is freed live space,
VACUUM-reclaimable; control rebuild at batch=1000 measured
freelist 22,148 with live pages at baseline size, confirming
16384 produces the more compact index). MATCH counts: 7/8
probes identical; `время` 7,517 → 7,596 (+79, superset, 0
lost) — all 79 extra docs contain `времён`. Control rebuild
at batch=1000 with current code also yields 7,596, proving
the delta is tokenizer drift since the shipped index was
built (Dec 13), not the batch size; table bytes identical
(LIKE counts and row count equal). SIGKILL mid-build (kill
at ~6 s of CREATE): reopen → integrity ok, CREATE rolled
back atomically (index absent, rows intact), full recreate
then succeeds with correct MATCH counts (18.5 s). Conclusion:
16384 verified at full scale (time/RSS/compactness/crash);
upstream PR remains permission-gated.

## Text compression experiments (152.1 MB payload, exact record bytes)

| Method | Size | Ratio | Random access |
|---|---|---|---|
| Stream zstd-3 | 44.8 MB | 0.295× | none |
| Stream zstd-19 | 30.6 MB | 0.201× | none |
| Chunked 4 KiB zstd-3 (+table) | 70.2 MB | 0.462× | per chunk |
| Chunked 16 KiB | 60.1 MB | 0.395× | per chunk |
| Chunked 64 KiB | 52.9 MB | 0.348× | per chunk |
| Chunked 64 KiB len-prefixed | 57.4 MB | 0.378× | per record in chunk |
| Per-record dict(110K) adaptive z3 | 91.6 MB | 0.602× | per record |
| Per-record nodict adaptive z3 | 125.3 MB | 0.824× | per record |

Notes: dict trained via `zstd --train` on 4,000 sample files;
zstd-5 per-record is worse than zstd-3 (0.731× vs 0.656× comp) on
tiny inputs. Recommendation for a storage slice: chunked 64 KiB
length-prefixed zstd-3 with offset table (57 MB, 0.378×) — random
access at chunk granularity, decompress-one-chunk per read.
Per-record dict adaptive (91.6 MB) only if record-level access
without chunk decompression is required. Raw:
`reports/raw/T24/{attr-raw.txt,compression_exp.log,dict_exp.log}`;
scripts in raw dir.

## dbstat (implemented 2026-12-13)

`core/dbstat.rs` (branch `t24-dbstat` 72dff72f72, merged
integration `a2b8729d08`): `InternalVirtualTable` following the
dbpage pattern (`conn.get_pager()`, schema snapshot via
`conn.schema.read()`, rootpages incl. sqlite_schema and backing
indexes). Walks every B-tree page-by-page: interior children,
overflow chains, freeblock chains counted in `unused`.
Semantics pinned differentially against SQLite 3.55 dbstat on
an identical fixture file (python-created: interior/leaf/
overflow/freeblock pages, index): **exact match** on pages,
payload, unused, ncell, mx_payload per name. Two semantics
discovered by the differential: payload excludes cell header
varints; pagetype vocabulary is `leaf`/`internal`/`overflow`.
Gated `cli_only` like dbpage.

On the Anatase copy it reconciles with page accounting and adds
new information: messages 49,146 pp (payload 175.4 MB incl.
record headers), FTS dir key index 19,465 pp live, and **3,270
allocated pages unreachable from any root** (orphans from past
FTS rebuilds — part of why DROP INDEX freed 22,736 pp vs 19,466
live). Raw: `reports/raw/T24/dbstat-differential.log`.

**Update (`f2959c8184`, 2026-12-14): the "orphan" hypothesis was
wrong — it was a dbstat bug.** The walker did not follow
overflow chains from *interior index* cells. Fixed walker also:
final overflow page payload = remaining partial bytes (tail
counts as `unused`), real SQLite `path` semantics (`%03x`
descent segments per cell index, `%03x+%06x` overflow suffix —
was a constant "main"), bounds-checked reads everywhere with
step-bounded freeblock walk, and a streaming cursor (rows
produced incrementally, memory O(depth + seen) instead of
materializing all rows). Per-page differential vs SQLite 3.55
(all columns incl. path) is now **exact** on four fixtures
(4096/512 B pages, deep trees, long overflow chains; raw in
`raw/T24/diff_dbstat.py` + `diff2.log`). Anatase reconciles
*exactly*: 71,883 dbstat rows (FTS-key overflow 22,591 = old
19,321 + the 3,270 previously "orphaned") + 22,085 freelist
= 93,968 pages. No orphan pages remain unaccounted.

## Chunked compression benchmarks (Anatase texts, record-aligned chunks)

Len-prefixed records packed into record-aligned chunks
(`reports/raw/T24/chunked_bench.py`):

| Codec | Chunk | Total | Ratio | Rand-read p50 | Rewrite chunk |
|---|---|---|---|---|---|
| zstd-3 | 4 KiB | 74.5 MB | 0.490× | 8 µs | 28 µs |
| zstd-3 | 16 KiB | 64.5 MB | 0.424× | 17 µs | 73 µs |
| zstd-3 | 64 KiB | 57.4 MB | 0.378× | 48 µs | 277 µs |
| zstd-3 | 256 KiB | 52.8 MB | 0.347× | 165 µs | 1020 µs |
| lz4 | 16 KiB | 93.1 MB | 0.612× | 5 µs | 30 µs |
| lz4 | 64 KiB | 85.3 MB | 0.561× | 19 µs | 130 µs |

16 KiB zstd-3 is the balanced point (0.424×, 17 µs random read,
73 µs rewrite); 64 KiB minimizes size (0.378×) at 48 µs/read.

## Compressed page cache (RAM-only, implemented; review fixes f4c38a6cc4)

First cut `a9f7388ebc` was rejected in review (three BLOCKs);
`f4c38a6cc4` fixes them:

1. **Dirty-spilled pages excluded.** `evictable()` admits
   dirty-but-spilled pages, but the tier now retains only
   strictly clean, loaded pages (`!is_dirty() && is_loaded()`);
   negative-control test `compressed_tier_dirty_spilled_not_retained`.
2. **Truncate/WAL-discard cover tier-only pages.** `truncate(b)`
   invalidates tier entries above `b`;
   `delete_clean_pages_after_wal_frame` clears the tier (entries
   carry no WAL tags). Negative-control test
   `compressed_tier_truncate_and_wal_discard` forces a tier-only
   page, truncates, and proves no resurrection.
3. **Honest accounting.** Entries are charged at post-shrink
   buffer `capacity()` + per-entry overhead (the earlier
   `data.len()` accounting underreported: 223 entries reported
   76 KiB while capacities summed to ~449 KiB); budget eviction
   is FIFO via an insertion-order deque, replacing the O(N)
   HashMap scan per eviction.

**Codec**: production codec is now the maintained pure-Rust
`lz4_flex` block codec (feature `compressed-page-cache-lz4`,
MIT, license in `licenses/lz4-flex-mit-license.md` + NOTICE).
The hand-written LZ77 remains only as a test-compiled A/B
baseline (`compress_lz77`, excluded from lz4 production builds).
**Update (`5e37479b21`)**: the tier is no longer auto-enabled
anywhere (production gate not passed); enablement is explicit
via `PageCache::set_compressed_cache_total_budget` (hot
capacity reserved + tier allowance = one soft total budget,
never advertised as a hard RSS cap) or the tier-only setter in
tests. FIFO is now intrusive (O(1) unlink, no stale slots, a
stale slot can no longer evict a newer retain of the same
key); recency records are budget-charged and capped at 1024
(oldest-half prune); compression scratch peak is tracked
separately. Promotion restores the source page's WAL tag
(frame, checkpoint epoch). Features off by default; no on-disk
format change. Demotion hysteresis unchanged (0.85 ratio,
0.70 after recent promotion). Invalidation on insert/upsert,
delete, clear, truncate, rollback discard (delete_clean clears
tier wholesale) retained.

**A/B at equal total RAM budget (1 MiB: 256 hot pages vs
128 hot + 512 KiB tier, 255 patterned 4 KiB pages, 10k sweep)**:
lz4_flex 528 ns/get vs LZ77 baseline 3422 ns/get, both
10000/10000 hits; codec sizes patterned 277 B vs 343 B,
text-like 72 B vs 151 B. Caveat: sweep promotes pages back to
hot, so ns/get mixes hot hits and decompressions; patterned
data compresses better than real DB pages.

Tests: codec round-trips (shapes incl. 100 KiB random,
text-like, match-heavy), malformed-stream rejection without
panic (truncations, bit flips, wrong-length, hand-crafted
invalid streams for baseline; truncations/bit-flips for lz4),
retain→promote byte equality, capacity-charged budget bound,
invalidation (upsert/delete/truncate/WAL-discard), dirty-spilled
and incompressible exclusion, intrusive-FIFO stale-generation
regression, WAL-tag round-trip (tier + PageCache),
total-budget bound, metadata-bounded cycles (200k in-suite;
ignored 10M probe run: 1.59 s, bytes=1436, meta=4).
Page-cache suite: 51/51 with lz4 feature; tier+codec 17/17
(lz4) and 15/15 (baseline); full lib suite with lz4: 2053
passed, only pre-existing `test_wal_readlock0_optimization_behavior`
fails (also on base). Clippy `-D warnings` clean on touched
files in both configs.

## Real Anatase pages: codec ratios by category (2026-12-14)

Sampled 300 pages/category (seed 42) from the Anatase copy
(`messages.db`, 93968 pages × 4096 B) via dbstat categories;
raw log `page_codec_bench.log`, script in raw/T24. C-library
bindings (python-lz4/zstd) — indicative, not lz4_flex numbers.
Freelist/other pages (25377 not in dbstat) are reported
separately and excluded from payload conclusions.

| Category | LZ4 | Zstd-1 | Zstd-3 | Zstd-19 | LZMA2-6 |
|---|---|---|---|---|---|
| table-leaf | 0.662 | 0.499 | 0.485 | 0.444 | 0.439 |
| table-overflow | 0.571 | 0.393 | 0.386 | 0.359 | 0.363 |
| table-internal | 1.003 | 0.764 | 0.742 | 0.565 | 0.450 |
| fts-overflow | 0.792 | 0.589 | 0.590 | 0.545 | 0.508 |
| fts-leaf | 0.550 | 0.457 | 0.458 | 0.428 | 0.392 |

Speeds: LZ4 enc ~500–1000 MB/s, dec ~3000+ MB/s; zstd-3 enc
~140–220 MB/s, dec ~650–880 MB/s; zstd-19/LZMA2 enc ~6–16
MB/s, LZMA2 dec only ~70–110 MB/s. Conclusions: (a) admission
gate matters — table-internal pages expand under LZ4 (1.003×)
but compress 0.450× under LZMA2, so per-category codec choice
beats one codec; (b) zstd-3 is the dense-cold sweet spot
(≤1–9% worse than zstd-19/LZMA2 at 10–30× encode speed and
~8× LZMA2 decode speed); (c) LZMA2 only wins on internal
pages, not worth it as a general tier codec under a total-cost
model dominated by decode.

Still open: real-DB equal-RAM-budget SQL traces (cold/warm,
mixed read/write, p95/p99, hit rate) with a Rust zstd codec
candidate, full SQL-level WAL/savepoint conformance run with
the tier enabled in a real pager (simulator/crash), adaptive
policy implementation (raw hot / fast warm / dense cold),
persistent compressed pages (T24.5).

**Zstd candidate + SQL differential (`705ba1a00b`, 2026-12-14).**
Pure-Rust encoders evaluated: `zstdx` 0.8 (MIT, enc+dec) is
rejected — MSRV 1.89 > pinned 1.88 (and ~60k lines from a
single author, 428 downloads); `ruzstd` is decode-only/other
candidates are tiny/unmaintained. Wired the maintained
`zstd` crate 0.13.6 (gyscos, BSD-3-Clause, C library via
zstd-safe/zstd-sys; license in `licenses/zstd-bsd-license.md`,
NOTICE entry; `cargo tree` shows a single direct dep edge)
behind feature `compressed-page-cache-zstd`, dispatch
precedence zstd > lz4_flex > LZ77-baseline. Rust A/B on real
Anatase page samples (300/category, seed 42;
`raw/T24/codec-ab-anatase.log`): lz4_flex vs zstd-3 ratios —
table-leaf 0.659 vs **0.485**, table-overflow 0.587 vs **0.386**,
table-internal 0.990 vs 0.742, fts-overflow 0.747 vs **0.570**,
fts-leaf 0.551 vs 0.458; encode 419–1235 vs 143–221 MB/s,
decode 2473–7507 vs 648–934 MB/s. Matches the earlier C-binding
Python numbers. Equal-RAM tier bench (synthetic patterned):
zstd sweep 1727 ns/get vs lz4 545 ns/get — the density/latency
tradeoff for the adaptive policy (lz4 warm, zstd cold).
SQL-level differential: same tursodb binary (both codec
features), `TURSO_COMPRESSED_CACHE_TOTAL` env on vs off over a
workload with `PRAGMA cache_size=32` (forces evictions into
the tier; allowance recomputed on retain after resize),
updates/deletes, BEGIN/ROLLBACK and SAVEPOINT rollback:
outputs **byte-identical** (`raw/T24/tier-sql-differential.log`).
The env gate is test-only enablement; the tier is still not
auto-enabled by default. Still open: adaptive policy
implementation (per-tier codec assignment by measured benefit),
real-DB equal-RAM traces with p95/p99/hit-rate, simulator
crash runs with tier on.

**Adaptive policy (`2944c46776`+`ff4c1b80d3`, 2026-12-14).**
When both library codecs are compiled and total tier budget
≥256 KiB, `retain()` runs: warm = lz4 admission at measured
ratio gates (0.85 first, 0.70 after recent promotion); pages
lz4 cannot hold fall back to cold zstd only at stricter
ratio (0.70, 0.60 after recent promotion), suppressed right
after a cold promotion (anti-thrash) and capped at 64 cold
recodes per 1024-retain window (bounded recoding).
Sub-budgets warm ¼ / cold ¾ enforced by oldest-of-subtier
eviction on the intrusive FIFO; per-entry codec tags +
per-subtier byte accounting. Single-codec and small-budget
builds keep prior behavior. Tests: warm/cold admission on
patterned vs alphabet-16 pages (lz4 1.004× rejected, zstd
0.522× admitted), anti-thrash drop, recode bound over 1100
retains, warm sub-budget enforcement — all green in every
feature combination (15–21 tests), clippy clean in both
baseline-only and both-codecs configs.
Equal-RAM bench (1 MiB total; per-get percentiles,
`raw/T24/tier-bench-adaptive-*.log`): hot-only 256pp p50
30–40 ns, 100% hits; hot128+tier both-codecs p50 **922 ns**
p95 1122 p99 1202, 100% hits (patterned pages stay warm —
zstd-for-all measured 1727 ns avg before the policy);
lz4-only tier p50 882 ns. Real-DB SQL trace (3000 rows,
cache_size=32, 40×81 point queries, median of 3 runs,
`raw/T24/tier-sql-trace.log`): tier-off 0.16 s vs tier-on
0.14 s, outputs identical — within noise at this scale with
OS-warm caches; no measurable regression and no honest
speedup claim at SQL level yet. The tier's value case is
retaining working sets larger than hot capacity within the
same total RAM (unit-level hit rates + Anatase ratios), not
raw speed on OS-cached small workloads.

**Simulator/crash with tier on (2026-12-14,
`raw/T24/tier-crash-sim.log`).** Deterministic mixed workload
(3000-row setup; 300 updates + 40 atomic BEGIN..COMMIT chunks
of 10 inserts + interleaved deletes) at equal total RAM:
tier-off = 160-page hot cache (640 KiB); tier-on = 32-page hot
+ env total budget 640 KiB. Completed runs: wall 19.97 s
(off) vs 20.45 s (on), disk bytes identical 491,520 (RAM-only
tier leaves no on-disk trace), final counts identical
(3360 rows). Kill runs (SIGKILL mid-workload after ~800
statements): both modes reopen integrity-ok with *identical*
state (3054 rows, exactly 6 chunks committed, 0 partial
chunks, 0 row-pattern violations), disk bytes identical
450,560. Cache-level percentiles/hit rates are in the
adaptive bench logs above (100% hits at saturated working
set, p50 922 ns adaptive). Honest limits: kill point is
time-based (~800 statements), not statement-counted;
SQL-level hit rate is not exposed by any stats API, so
hit-rate evidence is cache-bench-level. Production
enablement decision remains open (tier still env-gated
only, no default); persistent compressed pages are T24.5.

**LZMA2 evaluation + zstd dictionary arm (`5951fc79f9`,
2026-12-14; `raw/T24/codec-ab-lzma.log`).** Pure-Rust candidate
`lzma-rust2` 0.26.1 (Apache-2.0, MSRV 1.85, single direct dep
edge) wired evaluation-only behind
`compressed-page-cache-lzma2` (not in tier dispatch) and run
on the same Anatase page samples (dict 64 KiB), plus a
zstd-3 + 64 KiB raw-content dictionary arm (dict from the
category's first 16 sample pages — in-sample, recorded):

| Category | lz4 | zstd-3 | LZMA2-6 | zstd-dict64k |
|---|---|---|---|---|
| table-leaf | 0.659 | 0.485 | 0.424 | **0.373** |
| table-overflow | 0.587 | 0.386 | 0.348 | **0.292** |
| table-internal | 0.990 | 0.742 | **0.436** | 0.469 |
| fts-overflow | 0.747 | 0.570 | 0.494 | 0.536 |
| fts-leaf | 0.551 | 0.458 | 0.378 | **0.227** |

Speeds: LZMA2 encode 5–10 MB/s, decode 54–79 MB/s (20–40×
encode cost vs zstd-3, ~10× decode) — densest on internal
pages but loses total cost everywhere measured; **not
adopted**. Zstd-dict encode measured 22–44 MB/s with a fresh
CCtx per page (context reuse would amortize dictionary
loading; ratio evidence is the point), decode 517–965 MB/s
close to plain zstd-3. Dictionary-zstd is the promising cold
arm for the adaptive policy (per-category trained dicts are
the follow-up; in-sample dicts overstate gains, recorded).
Scratch: zstd bulk allocates compress_bound (4174 B avg cap
for 4 KiB pages) per call — already accounted via
shrink+capacity charging in the tier.

**Out-of-sample dictionaries wired (`d131e7c055`,
2026-12-14; `raw/T24/codec-ab-dict-oos.log`).** Proper
held-out protocol: zstd dictionaries *trained* with
`zstd::dict::from_samples` (64 KiB cap) on the first half of
each category's samples, measured on the disjoint second half
vs plain zstd-3 on the same half: fts-leaf 0.264 vs 0.464
(−43%), table-overflow 0.287 vs 0.392 (−27%), table-internal
0.540 vs 0.740 (−27%), table-leaf 0.378 vs 0.483 (−22%),
fts-overflow 0.531 vs 0.562 (−5.5%). Encode measured
21–40 MB/s with a fresh CCtx per page (dictionary loading
per call; context reuse is a follow-up optimization), decode
357–968 MB/s. The winning arm is wired into the adaptive
policy's cold path: the tier collects up to 64 KiB of page
samples, trains once, freezes the dictionary, and later cold
admissions use `EntryCodec::ZstdDict` (pre-freeze cold entries
stay plain zstd); anti-thrash/recode bounds apply unchanged.
Test: dict freezes after 16 patterned pages, mask-page cold
admission lands as ZstdDict and promotes byte-equal. All
feature combinations green (15–22 tests), clippy clean.

**Context reuse (`6d485b1183`, 2026-12-14).** The cold dict
path (and bench arms) now create CCtx/DCtx once at dictionary
freeze/load and reuse them, instead of per-call context
creation + 64 KiB dictionary load. Re-measured Anatase OOS
dict arm (`raw/T24/codec-ab-dict-reuse.log`): encode
21–40 MB/s → **140–276 MB/s** (comparable to plain zstd-3's
148–255 MB/s), decode 357–465 → **852–1564 MB/s** (now faster
than plain zstd on several categories due to smaller frames),
ratios identical (same frame format). The per-call creation
was the entire encode gap; dict-zstd is now a credible cold
codec on both size and speed.

**T24.5 persistent compressed pages prototype
(`280386358b`, 2026-12-14; `raw/T24/persist-anatase-ab.log`).**
Opt-in (`persistent-compressed-pages`) standalone page store,
deliberately separate from the SQLite file format: immutable
segment files (per-frame codec+CRC, directory footer read at
open without payload scans, newest-wins page map with
tombstones) published by tmp+fsync+rename segments plus a
CRC manifest whose rename is the commit point. Recovery
fails closed on torn manifest/segment directory, GCs orphan
segments at open, per-frame CRC catches payload corruption
at read while sibling pages stay readable. Codec per page by
measured shrink (lz4 preferred, zstd fallback, raw when
incompressible); auto-compaction above 8 live segments.
Tests: roundtrip/overwrite/delete/reopen, orphan-segment
crash recovery, corrupt-frame detection, compaction
shrink+preservation, raw fallback — 5/5 pass.
Anatase A/B vs RAM tier (1153 sample pages): persistent
3,161,103 disk bytes (2741 B/page, all pages stored),
put 19.6 MB/s, get 396 MB/s, all verified byte-equal;
RAM tier admitted 883/1153 by ratio gates at 2451
B/admitted-page charged. Honest scope: this is the
format+protocol prototype with equal-RAM store-level
comparison; pager/SQLite-format integration (page-map in the
pager, WAL interplay) is the follow-up gate, not claimed.

**Pager mirror integration (`d6d61c8f15`, 2026-12-14).**
`PersistentPages` is now wired into the pager write path
behind `persistent-compressed-pages` +
`DatabaseOpts::persistent_pages_dir` (Copy-compatible
`Option<&'static str>`; `TURSO_PERSISTENT_PAGES_DIR` env
fallback for CLI/tests; disabled under encryption since
cache pages are plaintext): dirty-page contents are
snapshotted before `commit_wal` clears the dirty set and
mirrored in `complete_commit` (after the WAL commit is
durable) as one mirror generation per DB commit. Mirror
failures are logged, never propagated (DB commit already
succeeded); a lazy one-time resync at the first mirrored
commit rewrites any missing/divergent DB pages into the
mirror (pager-init time has no readable page 1 on a fresh
DB — caught by the integration test, hence lazy).
Integration test: 200 rows + update/delete mirrored
byte-equal to DB pages via `persistent_mirror_page`,
rollback leaves manifest generation unchanged, standalone
`PersistentPages::open` sees the same generation.
SIGKILL CLI test (`raw/T24/persist-pager-crash.log`): killed
transaction → manifest gen unchanged (227), orphan prepared
segment tail retained only, DB integrity ok, killed rows
absent in both on/off modes.

**Read-through (`6d8c0531a0`, 2026-12-14) closes the read
side.** `read_page_into` now consults the mirror on cache
miss: CRC-verified compressed copy served and
cache-inserted (pending-read dedup like the disk path),
disk fallback on miss/error, hit/miss counters via
`persistent_mirror_stats`. Guards: lazy one-time resync
against DB contents before first mirror use (mirror reads
suppressed while resync in flight); dirty pages are
cache-resident so never reach the mirror branch; mirror is
written only by this pager's commits (single-writer
assumption under WAL locking, documented). The SIGKILL
reopen test caught a real panic in this path (resync
populated the cache between miss-check and mirror insert →
second-Page assertion in `PageCache::_insert`), fixed with
a cache re-check + pending dedup; integration test now
shrinks cache to 1 page and asserts mirror hits > 0 with
correct results. Crash re-run PASS both modes
(`raw/T24/persist-readthrough-crash.log`). SQLite file
remains source of truth and default format selection is
unchanged (feature+opt-in only).

## Tier production-enablement evidence package + decision (`t24-tier-package`, 2026-12-15)

Equal-total-RAM trace (new, `raw/T24/tier-equal-ram-trace.log`):
20000-row table (~2.6 MB), 3359 measured statements (3000
point reads, 300 updates, 60 range aggregates) in one paged
CLI session per mode, per-line `--timer` totals. ON =
`TURSO_COMPRESSED_CACHE_TOTAL=524288` (soft total incl. hot);
OFF = `PRAGMA cache_size=-512` (512 KiB plain cache; on-mode
session sets the same pragma so hot soft limits match).
Outputs byte-identical after stripping timer blocks.
p50 0.058/0.055 ms (parity), p95 54/54, p99 65/55, mean
5.169/4.568 ms (on −13%), max 243/152 ms. Physical disk
reads were 0 in both modes (OS page cache warm from setup;
`read_bytes` polled from `/proc/<pid>/io`) — this trace does
**not** evidence cold-HDD behaviour. Peak RSS (measured
phase rerun): off 29.5 MiB, on 31.2 MiB (+1.7 MiB at 512 KiB
budget: metadata + codec state + trained dict; soft budget
is not a hard RSS cap, as documented). Unit bench
(`compressed_tier_bench`): equal-budget configs both 100%
hits on the fitting working set; tier hit path decompresses
(~0.97 µs/get p50 vs 30 ns hot-only) — tier wins only when
the working set exceeds hot RAM *and* pages compress;
codec micro: patterned 4096 B lz4_flex 277 B vs hand-LZ77
343 B, textlike 72 B vs 151 B.

Correctness package re-run green: SQL on/off differential
MATCH (`raw/T24/tier-package-sqldiff.log`); crash-sim PASS
both modes (SIGKILL mid-mixed-workload, integrity ok,
pattern invariants hold, `raw/T24/tier-package-crashsim.log`);
unit suite 22/22 incl. invalidation/truncate/WAL-tag/
total-budget tests and the 10M promote/demote metadata
probe (`metadata_bounded_10m_cycles`, ignored-by-default,
run explicitly PASS, `raw/T24/tier-package-long-tests.log`).

Codec/dependency/MSRV audit (`raw/T24/tier-package-codec-audit.log`):
lz4_flex =0.14.2 pure Rust, MIT, rust-version 1.81 (≤ pin
1.88 ✓); zstd 0.13.6 + zstd-safe/zstd-sys, BSD-3-Clause,
rust-version 1.64 ✓ (FFI to bundled C zstd — the only
non-pure-Rust codec in the tier); lzma-rust2 0.26.1 pure
Rust, Apache-2.0, rust-version 1.85 ✓ (evaluation-only
feature, not in adaptive dispatch). Tree duplication
RESOLVED (`5a9de77cb4`, 2026-12-15): instead of bumping
tantivy, the tier pin moved =0.14.2 → =0.13.0 (the version
tantivy 0.26.2 already requires; `alloc` feature dropped —
unconditional in 0.13; safe-encode/safe-decode/
checked-decode unchanged). Workspace now carries a single
lz4_flex 0.13.0 (`cargo tree --duplicates` clean for it;
both parents on one version with the tier feature on).
API used (`block::compress/decompress`) is
signature-identical; codec output on bench inputs identical
(patterned 277 B, textlike 72 B per 4096 B — same as 0.14.2);
tier unit suite 22/22 and SQL differential MATCH on 0.13
(`raw/T24/lz4uni-*.log`); rust-version 1.81 ≤ pin. Tier
remains RAM-only/ephemeral (no persisted lz4 frames), so no
format-compat concern. Tier features remain non-default in
`core/Cargo.toml`; enablement is runtime env-gated
(`TURSO_COMPRESSED_CACHE_TOTAL`, unset = disabled).

**Decision recorded for owner: do NOT enable by default yet
— keep env-gated opt-in.** Correctness evidence is complete
and the equal-RAM result is positive but modest and
OS-cache-warm; the decisive cold/HDD mixed-workload trace
at equal RAM is still missing, and the per-hit decompress
cost (~1 µs) makes the tier a loss when the working set
fits hot RAM. Criteria that would flip this: (1) cold-cache
Anatase-scale trace at equal total RAM showing p50/p95 win
on HDD reads, (2) hit-rate instrumentation in SQL traces
(currently unit-bench only). No code change in this package
(evidence only); enabling later is a one-line feature/env
flip in `core/database.rs` + `core/Cargo.toml` defaults.

**Cold-cache Anatase trace addendum (2026-12-15).** Criterion
(1) measured directly (`raw/T24/tier-cold-trace.log`,
`tier-cold-trace-reversed.log`): fresh copies of the 368 MB
Anatase DB (2,260,410 rows), OS cache evicted per mode via
`posix_fadvise(DONTNEED)` after fdatasync (no passwordless
sudo for `drop_caches`; eviction verified by sequential-read
probe 4.1 s at HDD speed, then re-evicted so the probe
itself did not warm the measured phase). Equal 512 KiB soft
budget, 1239 statements (1200 random point reads + 40
range aggregates), per-line timer totals, physical
`read_bytes` polled from `/proc/<pid>/io`, outputs
byte-identical both orders. Pair 1 (off→on): p50 8.00/8.00
ms, mean 10.98→8.04 ms (−27% on). Pair 2 reversed (on→off):
p50 9.00/8.00, mean 8.74/7.98 ms (+9% on, p95/p99 also
worse on). Physical read bytes **identical** in all runs
(27,746,304 B): at 512 KiB budget over a 368 MB working set
the tier retains ~128–256 of ~95k pages, so random point
reads almost never hit it; latency deltas flip sign with
run order (HDD state/order effects dominate) and the
decompress overhead (~1 µs/hit) is visible in pair 2.
Verdict: criterion (1) **not met** — no consistent cold
win; decision stands (env-gated opt-in, no default).
Criterion (2) also remains unmet (hit rate still unit-bench
only; no SQL-trace instrumentation added). A future revisit
needs either a much larger budget-to-working-set ratio or a
locality-heavy workload where retained pages actually hit.

**Hit-rate instrumentation + wiring-bug correction
(`5e792de184`, 2026-12-15).** Criterion (2) instrumentation
now exists: `CompressedTier` counts promote hits/misses;
`PRAGMA compressed_tier_stats` returns `(hits, misses,
entries, bytes)` (zeros when disabled; documented in
`docs/sql-reference/pragmas.mdx`). Building it exposed a
real wiring bug: `Database` installed the env total budget
on `_shared_page_cache`, but `init_pager` constructed the
Pager with a fresh `PageCache::default()` — so
`TURSO_COMPRESSED_CACHE_TOTAL` never reached the live cache
and **all prior CLI tier traces were effectively tier-off
in both modes** (their on/off MATCH conclusions remain true
but trivially). Fixed via `Pager::new_with_cache` taking
the Database-shared cache (regression: storage/pager/
pragma suites 78/78, cov integration 6/6). Second config
trap found: tier allowance = total − hot_capacity×page_size
with a 200-page hot floor, so totals ≤800 KiB leave zero
allowance — earlier 512 KiB traces would have been inert
even with correct wiring.

Cold Anatase trace re-run correctly configured (2 MiB soft
total; on = 200 hot pages + ~1.28 MiB tier allowance, off =
512 plain pages; both orders; `raw/T24/tier-cold-hitrate*.log`):
on-mode counters **hits=2, misses=2423 (0.08%), entries=110,
bytes=316,940** — deterministic across both runs. Latency
parity both orders (p50 8.00 ms all runs; mean on/off
8.12/8.10 and 8.12/8.36), read_bytes on 27,746,304 vs off
27,697,152 both pairs (+49 KiB on despite 2 hits — readahead
noise), outputs identical. Verdicts: criterion (2)
**instrumentation met** (hit rate is now measurable in SQL
traces, and it is ~0% for random reads at this
budget/working-set ratio); criterion (1) **still not met**
— no cold win. Decision stands: env-gated opt-in, no
default. A revisit needs a locality-heavy workload or a far
larger budget-to-working-set ratio where retained pages
actually hit.

**Owner decision recorded (2026-12-15): tier stays env-gated.**
Explicit owner choice between enable-by-default and continued
opt-in, given criterion (1) measured not met: keep
`TURSO_COMPRESSED_CACHE_TOTAL` opt-in, no default enablement.
Revisit only with a locality-heavy workload or a far larger
budget-to-working-set ratio demonstrating retained-page hits.

## Upstream lag (checked 2026-12-15, rebased)

integration vs upstream/main: **0 behind, 154 ahead**
(rebased 2026-12-15 onto upstream/main `870f919318` from
stale base `0a340583ea`; pre-rebase tip preserved on
`preservation/integration-pre-upstream-rebase-20261215`;
new tip `0ebf8669b1` incl. post-rebase compile fixups).
Conflicts resolved semantically across hash_table,
optimizer (dual-param merge), Connection::new adoption,
BUILTINS registration, pager ownership. Verified:
turso_core lib 2160 passed (1 pre-existing failure),
cov/pbq/persist integration 15/15. Owner's RU-tokenizer PR
already upstream — patch-equivalent fork commits were
auto-skipped by the rebase. dbstat and the FTS-build
residue fix remain upstream candidates when the owner
gives permission.
