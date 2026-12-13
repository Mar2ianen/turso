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
inefficiency, not inherited behavior. Structural hypothesis (to
confirm in the fix slice): population writes tantivy segments via
`core/index_method/fts/` (build_segment → directory rows in the
backing btree); segment retirement/merge deletes superseded
segment rows *after* merged segments are written, so their pages
reach the freelist only once allocation is done and are never
reused within the build. Fix direction: within the CREATE INDEX
transaction, delete retired segment rows before writing merged
ones (atomicity is preserved — same txn), and/or trim trailing
freelist at build end. Touchpoints: `core/index_method/fts/mod.rs`
(build_segment ~2427, writer flush paths), `directory.rs` row
lifecycle. Acceptance: fresh-build freelist ≈ SQLite-class (<10%
of growth), crash/reopen + fresh-build tests, query results
unchanged. Next slice; upstream PR only with owner permission.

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

## Upstream lag (checked 2026-12-13)

integration vs upstream/main: **753 behind, 166 ahead**;
merge-base `0a340583ea` (2026-12-05); upstream tip `f015625af0`
(2026-12-12); integration tip `a2b8729d08` at last check. A rebase/sync slice is
separate work; dbstat and the FTS-build residue fix are upstream
candidates when the owner gives permission.
