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

## Compressed page cache (RAM-only, implemented)

Feature `compressed-page-cache` (off by default; pager enables a
32 MiB budget when compiled on): clean pages evicted by the
SIEVE clock may be retained compressed (dependency-free LZ77 in
`core/storage/compressed_tier.rs`) instead of dropped, and are
promoted back on access. HOT = raw resident pages, WARM/COLD =
compressed entries ordered by (promotions, last-access tick);
budget enforced on retained bytes; demotion hysteresis (0.85
ratio gate, 0.70 after a recent promotion). Correctness guards:
tier entries are invalidated on every content-changing path
(insert/upsert, delete, clear, truncate, rollback discard), so
stale images cannot resurrect; dirty/pinned/locked pages never
enter the tier. No on-disk format change.

Tests: retain→promote round-trip with byte equality, budget
bound, invalidation (upsert wins over stale image, delete and
truncate drop entries), incompressible pages skipped; existing
page-cache suite green with the feature on (47/47) and full lib
suite green except one pre-existing WAL failure (also on base).
Synthetic bench: 223 of 255 patterned 4 KiB pages retained in
76 KiB; 10k-get sweep 10000/10000 hits (zero disk-read misses
simulated at cache level). Real-DB page compressibility and
production enablement are follow-up measurements.

## Upstream lag (checked 2026-12-13)

integration vs upstream/main: **753 behind, 166 ahead**;
merge-base `0a340583ea` (2026-12-05); upstream tip `f015625af0`
(2026-12-12); integration tip `a2b8729d08` at last check. A rebase/sync slice is
separate work; dbstat and the FTS-build residue fix are upstream
candidates when the owner gives permission.
