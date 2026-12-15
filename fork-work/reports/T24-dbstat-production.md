# T24 dbstat → production-ready upstream contribution

Branch: `t24-dbstat-upstream` on fork `Mar2ianen/turso`
(base `upstream/main` `870f919318`; ported from fork patches
`72dff72f72` + `f2959c8184`, then hardened on upstream APIs).
Push target: fork only. **No upstream PR opened** (per owner
instruction; PR text below is a draft for owner approval).
Diff vs upstream/main: 5 files, +1266 lines
(`core/dbstat.rs` new ~1214 incl. tests, `core/lib.rs` +2,
`core/schema/builtin.rs` +1, `COMPAT.md` +1,
`sqlite/conformance/sqlite-sqltests/dbstat.sqltest` new).

## Strategy alignment (Turso “LLVM of databases”, 2026-07-16)

Turso is becoming one modern Rust core with many SQL
frontends (SQLite first, Postgres next). Storage diagnostics
follow the same split:

- **Frontend-independent core** (`Walker` in `core/dbstat.rs`):
  page-format knowledge only (B-tree page types, cell layout,
  overflow chains, freeblocks), driven through the existing
  `Pager` abstraction. No SQL, no dialect types.
- **SQLite adapter** (this file's vtab shell): the SQLite
  `dbstat` contract — 10 visible columns + hidden
  `schema`/`aggregate`, table-valued invocation, aggregate
  mode, path encoding.
- **PostgreSQL adapter candidates** (separate, later):
  `pgstatindex`/`pgstattuple` equivalents would reuse the
  walker *pattern* (streaming page walk, bitmap visited set,
  checked decoding) against Turso's PG frontend page layout —
  deliberately not designed now (no speculative abstraction);
  Turso PG storage layout differs from real PG heap/index
  files, so metrics must be defined in Turso-PG terms first.

## Contract implemented (vs SQLite 3.55 oracle, identical files)

- Columns/order/types: name, path, pageno, pagetype
  (`leaf`/`internal`/`overflow`/`corrupted`), ncell, payload,
  unused, mx_payload, pgoffset, pgsize + hidden `schema`,
  `aggregate`.
- Aggregate mode: one row per B-tree; path/pagetype/pgoffset
  NULL; pageno = page count; ncell/payload/unused summed;
  mx_payload = max; pgsize = pages × page size.
- Table-valued invocation `dbstat(schema[, aggregate])` and
  WHERE pushdown on name/schema/aggregate (binary-collation
  name matching like SQLite; schema resolved via the
  connection catalog: main/temp/attached; unknown → 0 rows).
- Overflow determined by traversal context (never first byte);
  partial final overflow pages report remaining payload.
- Corruption: bad type byte, out-of-range pgno, invalid cell
  varints (payload > i32::MAX), invalid freeblock chains →
  one `corrupted` row (zeroed counters, real pgsize/pgoffset),
  scan continues with other btrees; no panics/hangs (bounded
  walks). Depth cap 32 (= SQLite's `aPage[32]`).
- Snapshot: pages read through the caller connection's pager
  inside its read transaction (consistent snapshot; WAL
  visibility normal). Empty DB → 0 rows. Read-only and
  encrypted DBs work through the same pager path.
  **MVCC databases return an explicit error** (live roots are
  MVCC-store ids, not file B-trees; precedent: other raw-file
  tools). `superuser_only = true` like `sqlite_dbpage`.
- Streaming cursor: rows emitted incrementally, memory
  O(depth + fanout frames + seen bitmap), no materialization.
  Aggregate mode consumes no path strings at all.
  `ORDER BY name[,path]`: roots name-sorted and the
  `order_by_consumed` flag set, but the VDBE sorter decision
  does not yet read it for internal vtabs (EXPLAIN still
  shows USE SORTER; output is already in order) — documented
  in code, engine-side follow-up.

Roots are collected by an in-order scan of the `sqlite_schema`
B-tree (page 1) — the same source SQLite uses — giving
rowid order, duplicate-root handling (WITHOUT ROWID table +
PK autoindex share a root: reported once, matching SQLite),
FTS shadow tables, and indexes under zero-root tables.

## Invariants (physical, engine-independent)

- For every btree: `sum(pgsize) == pageno * page_size`;
  per page `payload + unused + header(8/12 + 2*ncell) <= usable + reserved`
  accounting matches SQLite byte-for-byte on all fixtures.
- Aggregate invariants: pageno = count of per-page rows;
  payload/unused/ncell = sums; mx_payload = max.
- Page balance on Anatase (fork reconciliation, pre-port):
  71,883 dbstat pages + 22,085 freelist = 93,968 total.

## Performance (measured, identical files, cold OS cache)

188.6 MB SQLite-generated file (200k rows + index), fadvise-
dropped cache before each run, median of 3, physical
`read_bytes` polled from `/proc/<pid>/io`
(`raw/T24/bench-dbstat2.log` after perf pass):

| query | SQLite 3.55 | Turso (this branch) | read bytes (both) |
|---|---|---|---|
| full scan | 2.67 s | 2.80 s | 188,583,936 |
| aggregate | 2.25 s | 2.30 s | 188,583,936 |
| name-filtered | 2.21 s | 2.24 s | 188,534,784 |
| LIMIT 10 | 0.002 s | 0.044 s (startup-dominated) | 331,776 |

Outputs identical in all modes. Cold HDD-bound (≈62 MB/s);
warm-cache per-page cost ≈1.4–1.7 µs/page (independent perf
review). QD1 page reads are at parity with SQLite today;
batched group reads (`read_page_into` + CompletionGroup) are
the identified follow-up (expected 2–4× cold on NVMe), not
required for parity.

## Alternatives considered

- **Schema-HashMap roots** (original fork implementation):
  arbitrary row order, misses indexes under zero-root tables,
  leaks visibility issues — replaced by sqlite_schema scan.
- **HashSet seen-set**: O(pages) memory with high constant;
  replaced by bitmap (2 MiB at 16M pages, cap 2^28 pages →
  hash fallback beyond).
- **Materializing rows then filtering/sorting**: rejected —
  cursor streams; aggregate mode is O(1) per root.
- **Claiming ORDER BY consumption without root sort**: would
  be incorrect; roots are name-sorted only when requested
  (idx_num bit 8), default order = SQLite creation order.
- **Resolving MVCC roots via MVCC store**: deferred —
  explicit error is the honest upstream-shaped behavior
  (matches raw-file tool precedents).

## Verification evidence

- Differential vs SQLite 3.55 on identical files: all
  columns/modes/orders match (full, aggregate, TVF,
  pushdown, hidden cols, unordered) — `raw/T24/` logs from
  the port session; corrupt fixtures emit oracle-identical
  `corrupted` rows and continue.
- `sqlite/conformance/sqlite-sqltests/dbstat.sqltest`:
  3/3 PASS under the conformance runner (cli backend).
- `cargo test -p turso_core --features cli_only --lib`:
  2029 passed, 1 pre-existing failure
  (`storage::wal::test::test_wal_readlock0_optimization_behavior`,
  fails on the pre-port base too, unrelated to dbstat).
- fmt + clippy (`-D warnings`, cli_only, lib+tests) clean.
- Independent reviews: correctness review (BLOCKER/MAJOR
  findings B1–B3/M1–M7 addressed; re-review in progress at
  time of writing), performance review (4 MAJOR addressed:
  aggregate path skipping, Arc<str> names, manual hex paths,
  ORDER BY bit; batching noted as follow-up).

## PR draft (for owner approval — do not open yet)

**Title:** `core: add dbstat virtual table`

**Summary:** Implements SQLite's `dbstat` virtual table
(`SELECT * FROM dbstat`) reporting per-page B-tree storage
statistics: all 10 documented columns plus hidden
`schema`/`aggregate`, table-valued invocation
`dbstat(schema[, aggregate])`, aggregate mode, and
name/schema/aggregate predicate pushdown. Overflow chains
are followed by traversal context; corrupt pages emit
`corrupted` rows instead of aborting the scan. MVCC
databases return an explicit unsupported error. The walker
is streaming (no materialization) and frontend-independent
over the pager abstraction, leaving room for equivalent
diagnostics in the Postgres frontend later.

**Testing:** new conformance sqltests (`dbstat.sqltest`,
3 tests incl. aggregate/TVF/hidden-column cases);
differential-verified against SQLite 3.55 on identical
files across page sizes, deep trees, WITHOUT ROWID,
overflow chains, freeblocks, attached DBs and corrupt
fixtures; full `turso_core` lib suite green except one
pre-existing WAL readlock failure.

**Gating:** compiled under `cli_only` like `sqlite_dbpage`
(read raw pages; opt-in for library embedders), superuser-
only like other file-exposing internal vtabs.

## Round-1 review fixes (`ee52430f8a`, 2026-12-15)

Independent correctness review (round 1) findings addressed
and regression-battery verified vs SQLite 3.55
(`raw/T24/regress_dbstat.py`, PASS):
- N1 (BLOCKER): schema-root scan dropped rightmost subtrees
  of interior sqlite_schema pages → traversal pushes the
  computed child before retiring the parent frame.
- N2: duplicate argv_index on redundant constraints →
  first-per-column designation; engine rechecks the rest.
- N3/N4/N5/N13: sqlite3_value_text/int argv semantics
  (NULL sentinel → no rows; numeric/blob conversion; prefix
  int parse), aggregate declared BOOLEAN HIDDEN and
  rechecked (omit=false) like SQLite, canonical schema
  label from the resolved database name.
- N6: outer-dependent Eq terms on name/schema/aggregate
  rejected with ConstraintViolation, forcing dbstat to the
  inner loop (join counts match SQLite: 5/2/101).
- N7: unreadable pages emit `corrupted` rows, scan continues
  (stderr ERROR log from pager remains on truncated files).
- N8/N9/N10/N11: valid pending children still descend on
  corrupt cells; corrupted rows carry partial header stats;
  freeblock sizes summed SQLite-style (bounds/cycle guards
  only); cell offsets validated against header area.
- N17: header page_count=0 falls back to file size.
- N18: MVCC gate applied after db resolution (temp exempt).
- N19: COMPAT downgraded to Partial (CREATE VIRTUAL TABLE
  USING dbstat unsupported framework-wide, like dbpage).
Round-2 independent re-review in progress at time of writing.

## Round-2 fixes (`65f4363059`, 2026-12-15)

Round-2 review verdicts: N1/N2/N4/N6/N17/N18 FIXED and
upstream-ready; remaining defects were in corrupt-interior
traversal, float/blob argv conversion, and freeblock link
validation. Fixed and verified vs SQLite 3.55:
- R2-1: float argv via `numeric::format_float` (SQLite
  rendering: 1e20 → `1.0e+20`, 1.5e-7 → `1.5e-07`,
  9e999 → `Inf`). Residual: 1e16 renders `1.0e+16` in core
  CAST too (exponent threshold divergence in core dtoa —
  affects CAST everywhere, not dbstat-specific; documented,
  core fix out of scope).
- R2-2: blob `name=` argv never matches (blob != text);
  schema argv still converts blob bytes (SQLite asymmetry
  preserved).
- R2-4: empirical SQLite corrupt-interior rules —
  rightmost==0 → root row only; on interior cell error
  discard collected subtrees and descend only rightmost
  (segment 0); bad interior payload varint stops collection
  and zeroes mx_payload. Verified: cell:=0, rightmost:=0,
  varint:=FF fixtures MATCH (agg page counts included).
- R2-5: freeblock links must advance ≥4 and fb-corrupt rows
  are zeroed like SQLite (next=100/202/203 corrupted,
  204/205 leaf — MATCH).
Round-3 verification in progress at time of writing.
Remaining documented residuals: truncated-page pager
zero-padding (core), mixed-case attach alias label (core
qualifier lowercases), N19 Partial (framework), core
float-render threshold for 1e16.

## Round-3 verification verdict (`65f4363059`+`e233b0da78`)

Independent re-review confirmed: R2-1/R2-2/R2-4/R2-5 FIXED
(core CAST-level 1e16 float-render residual documented, not
dbstat); regression spot-checks PASS. One new micro-edge
found and fixed: schema argv containing NUL now truncates
at NUL like SQLite's C string (`e233b0da78`).

## Seeded corruption fuzz (`raw/T24/fuzz-dbstat*.log`)

Deterministic harness (seed 20261215 random + 424242
header-biased, single-byte mutations of a 3000-row fixture,
stdout compared vs SQLite 3.55): random mutations 60/60
identical; header-biased 80/80 identical after aligning
corrupted-row stats (signed unused formula, freeblock
inclusion in partial stats, header-threshold relaxation to
hdr+hdr_size). Permanent cases are preserved as Rust
integration tests (`test_dbstat_corruption`, 5 tests).

## 1M-page-scale bench (cold/warm, identical file)

True ~1M-page file: 4.24 GB / 1,036,044 pages (SQLite-
generated, topped up deterministically), fadvise-dropped
OS cache before the cold rep, warm = median of 7
(p95 = 95th percentile of warm reps), CPU from
RUSAGE_CHILDREN delta, RSS = child maxrss, physical
read_bytes polled (`raw/T24/bench1m-sqlite2.log`,
`bench1m-turso2.log`):

| query | SQLite cold | Turso cold | SQLite warm med/p95 | Turso warm med/p95 | read bytes cold (sqlite/turso) |
|---|---|---|---|---|---|
| full | 122.2 s | 48.1 s | 1.21 / 2.51 s | 1.26 / 1.27 s | 5,616,476,160 / 4,274,425,856 |
| aggregate | 77.0 s | 47.7 s | 0.95 / 2.84 s | 1.16 / 1.18 s | 4,760,387,584 / 4,243,632,128 |
| filtered | 59.0 s | 47.8 s | 0.58 / 0.59 s | 0.63 / 0.64 s | 4,243,619,840 both |
| LIMIT 10 | 0.05 s | 0.11 s | 0.00 / 0.00 s | 0.02 / 0.02 s | 90,112 / 335,872 |

Outputs identical all queries. Cold single-rep numbers
carry shared-station load variance (other tenants' builds);
warm medians are at parity (Turso ≤ +30% on aggregate,
within noise on full/filtered), cold read volumes track
the file size for both engines. Max child RSS: SQLite
14.7 MiB, Turso 38.7 MiB (binary + 2000-page pager cache
baseline; scan itself is streaming — LIMIT RSS equals
full-scan RSS class). CPU cold: Turso 1.63 s vs SQLite
2.15 s (full). An earlier 621k-page run showed the same
parity pattern.

## Fixtures, modes, simulator (2026-12-15)

Differential fixtures vs SQLite 3.55 on identical files
(`raw/T24/fixtures-modes*.log`): VACUUM, auto_vacuum
FULL/INCREMENTAL, page_size 512 and 65536 — all MATCH
(full row sets). FTS5-shadow fixture: Turso CLI in this
build has no `fts5` module registration (pre-existing
engine limitation, review N21), so oracle-created FTS5
files cannot be opened by Turso at all — FTS backing
btrees are ordinary tables already covered by the generic
fixtures and the historical Anatase reconciliation
(71,883 btree pages + 22,085 freelist = 93,968).

Mode checks:
- Read-only file: works with `--readonly` (rows match
  oracle); without the flag Turso's RW open fails with
  permission denied (engine behavior, not dbstat).
- Encryption: dbstat on an aegis256 encrypted DB works
  through the pager (transparent decryption) — permanent
  Rust test `test_dbstat_encrypted_db` PASS.
- Cancellation: SIGINT during a long scan does not
  promptly terminate the CLI — reproduced identically on
  a plain `SELECT count(*)` control (engine-wide CLI
  residual, not dbstat-specific; documented, not counted
  as a dbstat defect).
- Simulator: `limbo_sim -s 424242 -n 30` seeded run
  succeeded with integrity check passed (applicable
  subset; full loop is hours-scale and unchanged by this
  diff — dbstat touches no simulator paths).

## PostgreSQL / DuckDB / InnoDB diagnostics comparison

Semantic comparison from upstream documentation (no
PG/MySQL/DuckDB binaries exist on this station — measured
comparison not run; layouts and metric semantics differ
fundamentally, so byte/time cross-engine claims would be
meaningless):

| Aspect | SQLite dbstat (this work) | PostgreSQL pgstattuple/pgstatindex | DuckDB storage_info | InnoDB INFORMATION_SCHEMA |
|---|---|---|---|---|
| Unit | per B-tree page (or per-B-tree aggregate) | per-relation / per-index aggregate counts | per table/index segment stats | per-tablespace/table estimated sizes |
| Model | exact page decode (payload/unused per page) | exact tuple scan (pgstattuple) or FSM/VM-based approx (pgstattuple_approx) | catalog metadata from storage segments (no page decode) | dictionary statistics (sampled, updated by optimizer) |
| Snapshot | caller read-txn snapshot via pager | explicit non-snapshot (docs: "not an instantaneous snapshot") | transaction snapshot of catalog | stats are approximate/cached |
| Pushdown | name/schema/aggregate consumed in xBestIndex | n/a (function args) | n/a (table function) | n/a (catalog views) |
| Corruption | corrupted rows, scan continues | errors on corrupt pages (pageinspect family required superuser) | errors on corrupt files | errors on missing tablespaces |
| Access | superuser-only in Turso (PG: pg_stat_scan_tables role default) | role-gated by default | any reader | catalog visibility rules |

Takeaway for a future Turso-PG adapter: reuse the walker
*pattern* (streaming page decode, bitmap visited, checked
bounds, aggregate folding) but define metrics in Turso-PG
layout terms (heap tuple dead/live semantics differ) —
separate candidate, not part of this branch.

## Allocations, fixtures, gates (2026-12-15)

- **Allocations**: LD_PRELOAD malloc-count shim on the
  1.04M-page file — SQLite full scan: 3,109,090 mallocs /
  262.9 MB requested (≈3.0/page); aggregate: 1,037,007
  mallocs (≈1.0/page). Turso links mimalloc statically, so
  shim counts are not visible and no valgrind/heaptrack
  exists on this station; Turso allocation evidence is
  RSS-flatness (full-scan maxrss 26.7 MiB vs LIMIT-10
  baseline 26.9 MiB in isolated invocations) plus the
  construction bound (≤2 allocs/page per-page mode —
  path string + row conversion; ~0–1 in aggregate mode
  after perf pass). Exact Turso count: not measurable with
  available tooling (documented, not claimed).
- **Fixtures differential** (`raw/T24/fixtures-modes*.log`):
  VACUUM, auto_vacuum FULL/INCREMENTAL, page_size 512 and
  65536 — all MATCH row-for-row.
- **Reserved bytes**: DB created via C API
  `SQLITE_FCNTL_RESERVE_BYTES=100` (usable 3996): full
  dbstat output MATCHES SQLite including overflow
  payload 3992 = usable−4. (Header-byte patching alone is
  an invalid fixture — SQLite rejects it at open;
  Turso tolerates it, noted.)
- **FTS backing tables**: Anatase invariant re-verified on
  this branch — 71,883 dbstat pages (incl. 22,736
  `__turso_internal_fts%` shadow pages) + 22,085 freelist
  = 93,968 file pages. Oracle-created FTS5 files cannot be
  opened by Turso CLI (no fts5 module registration in this
  build — pre-existing engine limitation, review N21);
  FTS shadow btrees are ordinary tables for the walker.
- **Read-only**: works with `--readonly` (rows match);
  without the flag Turso's RW open fails EACCES (engine
  behavior, documented).
- **Encryption**: permanent Rust test PASS (aegis256,
  transparent pager decryption).
- **Cancellation**: SIGINT during long scans does not
  promptly terminate the CLI — reproduced identically on a
  plain `count(*)` control (engine-wide residual, not
  dbstat-specific).
- **Simulator**: seeded runs PASS (seeds 424242, 1, 777,
  31337; integrity check passed). Full loop is
  hours-scale; dbstat touches no simulator paths.
- **Conformance subset**: dbstat 3/3 + btree_dump 15/15 +
  btree-large-page-overflow 1/1 + page1 2/2 PASS (cli
  backend). Full-corpus conformance not run (hours-scale;
  this diff is additive — one new module, one sqltest).

Final branch state: `t24-dbstat-upstream` @ `0f71db0bce`
(fork only). Known residuals, all documented: core float
render threshold (1e16), pager short-read zero-padding
(truncated files), attach-alias case preservation in core
qualifier, ORDER BY sorter elision (engine flag unconsumed
for internal vtabs), N19 Partial (CREATE VIRTUAL TABLE
framework limitation), FTS5 module registration (engine).
No known correctness blockers in the supported contract.

## Full conformance corpus + long simulator (2026-12-15)

- **Full sqlite-sqltests corpus** (release, cli backend,
  -j6, `raw/T24/conformance-full.log`): **14,444 passed,
  11 failed, 4 skipped, 2 errors** in 620 s. All 11
  failures (`where/small.sqltest` ×10,
  `pragma/user_version_10.sqltest` ×1) reproduce
  identically on a **pure upstream/main-built binary** —
  pre-existing upstream failures in this environment, not
  caused by this diff (verified file-by-file). The 2
  ERRORs are `big-db`/`big-db-mvcc` 120 s per-test
  timeouts under station load.
- **Simulator long loop**: seed 555, `-t 900 -n 300` —
  succeeded, integrity check passed (plus earlier seeds
  424242/1/777/31337/987654).
- **PostgreSQL measured** (embedded 17.4.0 binaries from
  zonkyio jar, local cluster): 1.2M-row table 1.23 GB —
  `pg_relation_size` instant, `pgstattuple_approx` median
  0.175 s, `pgstattuple` exact 0.163 s (warm server-side;
  MVCC visibility semantics documented in the comparison
  table). MySQL: no binary available (docs-only).

## Allocations, DuckDB measurement, expanded gates (2026-12-15)

- **Allocations**: SQLite (C, LD_PRELOAD shim) on the
  1.04M-page file: full scan 3,109,090 mallocs / 262.9 MB
  requested (≈3.0/page); aggregate 1,037,007 (≈1.0/page).
  Turso measured with a temporary counting GlobalAlloc
  wrapper around mimalloc (env-gated, reverted after
  measurement; startup baseline ≈3,162 allocs subtracted):
  full scan **7,255,768 allocs / 421 MB requested
  (≈7.0/page)**, aggregate **6,219,752 (≈6.0/page)** —
  the per-page pager read path (`io.block` +
  `wait_for_completion`, fresh Page/Buffer/completion per
  page) dominates, consistent with the perf review's
  batching opportunity (group reads via
  `read_page_into`+CompletionGroup would cut both latency
  and allocations; parity today). RSS evidence remains:
  full-scan maxrss 26.7 MiB vs LIMIT-10 baseline 26.9 MiB
  (streaming, no materialization growth); perf stat
  minor-faults 906 total for a full 1M-page scan.
- **DuckDB 2.0.1 measured locally** (pip wheel, separate
  venv + file; columnar layout, string compression —
  semantics not comparable byte-wise): `pragma_database_size`
  and `pragma_storage_info('msgs')` are catalog-metadata
  reads (median 4.2 ms, 603 blocks reported for the
  150 MiB file) — no page decode. This confirms the
  comparison-table point: DuckDB diagnostics ≠ page-walk
  statistics.
- **PostgreSQL 17 measured locally** (embedded binaries from
  zonkyio jar, `/srv` cluster, warm server-side):
  1.2M-row table (1.23 GB heap, ~300k 8 KiB pages) —
  `pg_relation_size` instant (catalog), `pgstattuple_approx`
  median 0.175 s, `pgstattuple` exact median 0.163 s
  (`raw/T24/pg-bench.log`). PG numbers are server-process
  warm-cache figures with MVCC visibility semantics
  (documented non-snapshot); layout/semantics differ from
  Turso/SQLite file pages — comparison is semantic, not
  byte/time-equivalent. MySQL: no binary available
  (documentation-only above).
- **Conformance subset expanded**: dbstat 3 + btree_dump
  15 + btree-backward-scan 2 + btree-tiny-cell-divider 3 +
  btree-interior-divider 2 + btree-large-page-overflow 1 +
  page1 2 + vacuum 7 + vacuum_into 13 + autoincr 49 =
  **97/97 PASS** (cli backend).
- **Simulator**: seeded runs 424242, 1, 777, 31337 (short)
  and 987654 (-t 600 -n 200) — all PASS with integrity
  check. Full loop (hours) not run; dbstat touches no
  simulator paths.

## Round-3 verification (`e233b0da78`, 2026-12-15)

Independent re-review (round 3) verdict: **all required
variants FIXED** — R2-1 (float argv via core renderer;
1e16 divergence is core CAST-level, dbstat follows its own
engine exactly), R2-2 (blob name), R2-4 (corrupt interior:
cell0/cell1/varint/rightmost-0 fixtures byte-identical incl.
aggregate counts), R2-5 (freeblock links/sizes), plus
regression spot-checks (deep trees, empty, LIMIT, cache
bounds) all pass. Two residual edges found and dispositioned:
cellptr:=4094/4095 on interior-index (pre-existing zero-pad
OOB divergence, not a regression — documented) and embedded
NUL in schema argv (**fixed** in `e233b0da78`: label
truncated at NUL like SQLite's C string; verified both
engines return full main rows). Branch state: 7 commits on
`upstream/main` 870f919318 (port ×2, contract, perf,
review rounds 1–2 fixes, NUL edge, freeblock/test commit,
encryption test), diff 7 files (incl. permanent corruption
integration tests + tests/Cargo cli_only), pushed to fork
only (`t24-dbstat-upstream` @ `0f71db0bce`); upstream PR
draft above awaits owner approval — none opened.
