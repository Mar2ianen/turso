# T25 — Adaptive Storage Lifecycle (research + design)

Status: PROTOTYPE IMPLEMENTED 2026-12-14 (`468c2b3bac`, feature
`coverage-map`, store-level; SQL wiring later) on top of the
design below. Implemented: `Lookup::{Hit,Absent,NotCached}`
over declared Durable/Recoverable ranges with versioned hole
bookkeeping (put/delete/evict/fetch shrink/grow holes,
mark_absent for provider-confirmed absence), TTL expiry with
lazy hole re-opening, pinning, byte-budget accounting,
transactional eviction (plan/commit with commit-time recheck;
cost-aware order cheap-restore-first then LRU; durable items
never evicted), `ensure_complete` guard returning exact hole
ranges (uncovered subranges = incomplete, conservative),
coalesced concurrent fetch (in-flight registry + condvar —
each key fetched exactly once across 8 threads in test),
CRC-checked snapshot persistence (tmp+fsync+rename,
fail-closed recovery, stray tmps ignored). Tests 7/7:
trichotomy+TTL, completeness guard, eviction order/pins/abort,
budget, coalescing concurrency, 500-op replay determinism,
persistence roundtrip + torn rejected
(`raw/T25/t25-coverage-tests.log`). A deadlock in the first
collect path (re-locking the state mutex) was caught by the
concurrency test timing out and is fixed.

**SQL aggregate path (`ca9ead9b5b`, 2026-12-14).** `cov_*`
scalar functions behind `coverage-map` over one global
`CoverageMap`: `cov_declare_range/put/get/state/mark_absent/
evict_to/ensure/count/fetch/mock_set/reset`. `cov_count(start,
end, tick)` is the guarded aggregate: it calls
`ensure_complete` first and returns an `Incomplete` error
naming the exact holes instead of a partial count.
Mock-provider refill goes through the same coalesced
`fetch_many` (provider = in-memory mock table behind
`cov_mock_set`). Integration test: partial count errors with
holes; fetch-fill ids 0..1000 → exact count 100;
evict-to-zero re-opens holes and count errors again; durable
range counts exactly. CLI differential (same SQL, binaries
built ±feature): ON → `incomplete coverage: holes=[(0, 5),
(6, 1000)]` after one put; OFF → `no such function: cov_count`
(`raw/T25/cov-sql-differential.log`). Still open: provider
bound to real IO/table scans, planner-level aggregates over
ordinary tables, multi-connection locking (the SQL global map
is process-local by design in this slice).

**Provider binding + flock test (`4f03b2a2e4`, 2026-12-14).**
`TableScanProvider` binds the fetch path to a real backing
table: host-side `fetch_many` range-scans
`SELECT id, v FROM t WHERE id BETWEEN ? AND ?` through the
connection (one prepared statement per coalesced fetch;
identifiers validated) and fills the same global map the SQL
guard reads — integration test: 100 hits + 900
provider-absent from a real `provider_data` table, then
`cov_count` exact. Honest boundary: ext-API scalar functions
have no connection access and nested queries during statement
execution would deadlock, so SQL `cov_fetch` keeps the
in-memory mock; the real-table binding is the host-side
provider used between statements (documented in code).
Multi-connection: `TxPbqStore` flock is now unit-tested —
second live instance fails with a locked-store error (never
corrupts), opens cleanly after the first drops. Still open:
planner-level aggregates over ordinary tables, cross-process
coverage-map sharing (SQL global map remains process-local).
Sources: owner review of Telegram Android / TDLib / ZLeanStore sources (2026-12-13);
fork measurements in T07/T24 reports. Items marked *(reported)* are
owner-verified from upstream sources, not re-fetched here.

## Prior art

### Telegram Android (Java over SQLite)
- `AutoDeleteMediaTask`: media GC at most once/24h; excludes in-use
  files; per-chat TTLs via file DB + exceptions; when the size limit
  is exceeded, evict by last-use time (*reported*). Default retentions
  (*reported*, CacheByChatsController): private chats ∞, groups 30d,
  channels 7d, stories 2d. The size cap (`cache_limit`, e.g. 4 GiB)
  bounds media files, not the SQLite file.
- `MessagesStorage.clearLocalDatabase()`: semantic eviction inside
  SQLite — excludes encrypted dialogs, keeps rows referenced by
  `last_mid`/`last_mid_i`, deletes cached history + derived indexes,
  rebuilds holes tables, then VACUUM (*reported*).
- Holes: `messages_holes(uid, start, end)` records missing ranges;
  reads check range membership (*reported*: `createFirstHoles`,
  read-path checks). The DB remembers what it does not have locally
  and may need to refetch.

### TDLib (C++)
- `StorageManager`/`FileGcWorker` (*reported*): stats → exclude
  protected types/chats/recent files → TTL expiry → LRU eviction to
  size/count limits; daily-ish scheduled GC with jitter, statistics,
  cancellation; `optimizeStorage` API exposes size/TTL/count/type/
  per-chat-exception knobs. GC noted by its own authors as
  memory-hungry (full stats in RAM). Operates on files, not DB pages.

### Compressed-page precedents (*reported*)
- ZLeanStore (VLDB 2026): independently compresses 4 KiB pages and
  packs them; YCSB-A throughput ×1.65–2.24, flash writes ÷6.2–9.8/txn.
- InnoDB: compressed page cache keeps a compressed copy on eviction;
  policy balances CPU vs I/O.
- SQLite ZIPVFS: variable-length page mapping exists in the SQLite
  ecosystem (logical page ids stable, physical packing variable) —
  but physical format then diverges from standard SQLite files.

## Design for Turso (proposal, not committed format)

Three independent attributes per data class: **hotness** (access
temperature), **recoverability** (durable / re-derivable / rebuildable),
**compressibility** (measured per page/class). Lifecycle actions:
Promote (decompress to RAM), Compress (densify), Invalidate (drop
derived), Reclaim (physical GC, snapshot-aware).

| State | Representation |
|---|---|
| Hot, current | uncompressed in RAM |
| Cold, current | dense compression (target ≈200 MB Anatase-class DBs: chunked zstd text 57 MB + FTS-residue fix + PBQ vectors 880 MiB→ per-class) |
| Recoverable cache | budget eviction by cost, not just LRU |
| Stale derived | invalidate + lazy rebuild |
| Unreferenced by any snapshot | physical GC |

Content-aware codec choice (pager gets page-class hints):
text → zstd+dict/chunked; B-tree keys → prefix/delta; FTS postings →
delta+bitpacking; JSONB → structural; PBQ vectors → raw/light
(already dense); hot mutable pages → raw/LZ4.
Cost model per page: `C = f_r·(T_io + T_decode) + f_w·T_encode + λ·S`,
λ = dynamic price of RAM/disk; hysteresis against re-compression churn.
Evidence from fork measurements: PBQ scan is stage-0-bound (~37 MB
head reads/query at 261k rows), so physical layout (packing, sorted
candidate reads) matters as much as codec choice; mmap-fault cold
reads measured 1.8 s vs 5 ms warm (T07) — batched pread/async IO is
required, fault-driven access is not an IO strategy.

Physical sketch: stable logical page ids + variable-length packed
physical blocks + transactional page map (out-of-place writes,
map flip in-txn, old versions freed after snapshot release).
T24.4 (compressed page cache in RAM only, HOT/WARM/COLD tiers)
is implementable without changing the on-disk format at all and
multiplies effective cache capacity (~3× at 256 MiB budget →
~640 MiB equivalent, before allocator/metadata overhead).

### Recoverable ranges (the Telegram-holes idea, engine-level)
Three-state lookup:
```
enum Lookup<T> { Hit(T), NotFound, NotCached }
```
App declares a restore provider per recoverable table/range; the
engine owns eviction, holes bookkeeping, refetch coalescing.
Correctness boundary (hard requirement): ordinary SQL must never
silently return partial aggregates over missing ranges
(`COUNT(*)` over a hole must error or return an explicitly-marked
incomplete result — design decision, default = error). Eviction of
recoverable rows is a transaction (indexes updated atomically);
non-recoverable data (secrets, drafts, durable rows) is never
auto-classified as cache. Cost-aware eviction can beat Telegram's
LRU: cheap-to-restore evicted first, expensive kept compressed.

Anatase policy sketch (owner): message archive = durable + lossless
compression; PBQ embeddings = derived + compressed; `/userstats`
results = invalidate-on-dependency-change; RAG cache = cost-aware
eviction; external API answers = TTL+eviction; old MVCC versions =
snapshot-aware GC.

## Slices (in dependency order)
- T24.1 `dbstat` vtab (diagnostics first; design in T24 report).
- T24.2 FTS-build freelist residue fix (16,238 pages reproduced on
  fresh DBs; upstream-PR candidate pending owner permission).
- T24.3 Chunked zstd text storage (64 KiB len-prefixed, 0.378× measured).
- T24.4 Compressed page cache HOT/WARM/COLD (RAM-only, no format change).
- T24.5 Persistent compressed pages (page map; format decision gated
  on T24.1–T24.4 evidence; batched-read IO path from T07 cold lesson).
- T25 Recoverable ranges + lifecycle policies (Lookup trichotomy,
  holes, provider API, SQL completeness semantics).

## Planner-level guard over ordinary tables (`c58817e3fe`, 2026-12-14)

`cov_bind_table(name, start, end)` declares a recoverable range
and binds it to a table. At compile time (`compile_cmd`, Root
origin only, **before** plan-cache lookup so cached plans cannot
bypass), the guard walks the AST: any aggregate select (builtin
aggregate functions — count/sum/avg/min/max/total/group_concat/
string_agg/array_agg, `count(*)`, or GROUP BY; including
aggregate subqueries in expressions and FROM subqueries) over a
bound table must find the bound range complete via
`ensure_complete`. Holes reject the statement with
`incomplete coverage: holes=[...]` naming exact ranges — no
execution, no partial count. Non-aggregate reads over bound
tables and all queries over unbound tables are unaffected.
Entry points covered: prepare/query/execute (the CLI's
`query()` path initially bypassed a prepare-only hook — caught
by the CLI differential, fixed by moving the hook into
`compile_cmd`).

Deadlock found and fixed during development: the global map
lock became `parking_lot::ReentrantMutex` because
`TableScanProvider::fetch` prepares statements while
`fetch_many` holds the map (provider-refill test hung; fixed,
plus `CoverageMap::reset()` replacing assignment through the
guard).

Evidence: integration `test_cov_planner_guard_aggregates`
(count/GROUP BY/subquery rejected with `(0, 1000)` hole,
partial coverage rejects naming `(500, 1000)`, complete →
exact answers, non-aggregate/unbound unaffected) PASS;
cov suite 3/3 + unit 7/7 (replay/concurrency/crash-snapshot
tests from prior slices still green); CLI on/off differential
PASS (`raw/T25/cov-planner-differential.log`). Limitations
(documented in code): builtin aggregates only (custom/user
aggregates undetected), process-global map (cross-process
sharing still open), guard checks coverage at prepare time
(no intra-statement TOCTOU tracking).

## Cross-process sharing (`308c70a07a`, 2026-12-14)

File-backed snapshot sharing with `open_shared` /
`persist_shared` / `refresh_shared`: flock on `<path>.lock`
held only during open/persist/refresh critical sections;
publish via per-pid tmp + fsync + atomic rename + dirsync.
Model is explicit-sync, last-writer-wins (no merge) —
documented, not transactional multi-writer. Recovery is
fail-closed: corrupt/torn snapshots error (`Corrupt`) and
leave in-memory state untouched, never silently empty.
Snapshot format v2 appends `table_guards` so bindings
survive sharing; parser accepts v1. SQL surface:
`cov_share_init(path)` (absorb snapshot into the global
slot), `cov_share_sync()`, `cov_share_refresh()`. The
planner guard then enforces completeness in any process
that initialized from the shared snapshot.

Evidence: unit 9/9 incl. two-map roundtrip (binding
preserved, refresh visibility, corrupt fail-closed) and
4-thread concurrent persisters always leaving a parseable
snapshot (`raw/T25/t25-xproc-unit.log`); cov integration
3/3; two-process CLI differential PASS
(`raw/T25/cov-xproc-differential.log`): incomplete synced
state → fresh process aggregate rejected with named holes;
peer completes + syncs → fresh process exact count/sum;
garbage snapshot fails closed at init. Remaining T25
limitations: no automatic invalidation (refresh is
explicit), builtin-aggregate detection only, prepare-time
guard (intra-statement TOCTOU still open).

## Execution-time TOCTOU revalidation (`7196fad5a7`, 2026-12-14)

The compile-time guard left a prepare→execute window:
coverage revoked after prepare (eviction, reset+rebind, or
a peer process's sync) would still serve partial aggregates
from the prepared program. `Statement::_step` now re-runs
the planner guard at execution start (`Init` state — first
step after prepare/reset, top-level origin only) against
current coverage by re-parsing the stored SQL; incomplete
bound ranges error before any row. Fast path
(`global_has_table_guards()` emptiness) keeps unguarded
statements at one check. Subprograms are exempt (consistent
with the compile-time Root-only hook).

Evidence: `test_cov_planner_guard_toctou_revalidation` —
prepared `count(*)` runs while complete; coverage revoked
post-prepare → step errors naming `(0, 1000)` instead of
returning the count; completeness restored → same prepared
statement works. Mutation control executed: disabling the
revalidation call makes the test fail (step returns `Row`)
— `raw/T25/t25-toctou-mutation.log`. Cov suites green:
integration 4/4, unit 9/9 (`raw/T25/t25-toctou-cov-tests.log`).
Residual narrowed and documented: revocation *during* a
single execution (between row steps) is not rechecked;
custom-aggregate detection and automatic refresh
invalidation remain open.

## Mid-execution revocation recheck (`77de94de65`, 2026-12-14)

Closes the between-row-steps window. Coverage-map `State`
gains a monotonic `generation` bumped by every structural
mutation (declare/put/delete/mark_absent/evict via delete/
bind; `reset()` preserves monotonicity). `Statement`
captures the generation at execution start (the existing
Init revalidation) and every subsequent `_step` compares
cheaply (one lock, only when table guards are bound); on
change it re-runs the full guard and errors before
producing more rows. Test
`test_cov_planner_guard_mid_execution_revocation`: prepared
GROUP BY aggregate yields its first group row, coverage is
revoked mid-execution, next step errors
`incomplete coverage: holes=[(0, 1000)]` instead of
streaming remaining groups. Mutation control executed:
disabling the mid-step check makes the test fail (step
returns `Row`) — `raw/T25/t25-midexec-mutation.log` (an
initial mutation attempt silently didn't apply due to a
fmt-joined pattern; redone with assert + verified).
Suites: integration 5/5, unit 9/9
(`raw/T25/t25-midexec-cov-tests.log`). Residual now bounded
to revocation racing *within* a single vdbe step (between
the step-entry check and AggFinal inside that call);
custom-aggregate detection and automatic refresh
invalidation remain open.

## Custom aggregate registry (`ad16a2d84f`, 2026-12-14)

`CoverageMap::register_aggregate_function` /
`unregister_aggregate_function` (case-insensitive,
generation-bumped so execution-time rechecks pick changes
up) feed the guard walker via `is_aggregate_name` alongside
the builtin set. SQL: `cov_register_aggregate(name)`
(1=new, 0=already present) and `cov_unregister_aggregate`.
Snapshot format v3 appends the registry; parser accepts
v1/v2/v3. Previously undetected custom aggregates are now
guarded once registered — registration is the explicit
operator action (by design: the engine cannot distinguish
custom aggregates from scalars syntactically).

Evidence: integration
`test_cov_custom_aggregate_registry` — unregistered name
invisible to guard (engine error only); registered +
holes → `incomplete coverage: holes=[(0, 1000)]`; complete
→ guard passes (engine error only, proving rejection came
from the guard); unregister → invisible again. Mutation
control executed: disabling the registry lookup makes the
test fail (`no such function` instead of incomplete).
Unit `custom_aggregate_registry_persists` (v3 round-trip)
PASS; suites integration 6/6, unit 10/10
(`raw/T25/t25-customagg-*.log`). Remaining open: automatic
refresh invalidation, within-step race (documented above).

## Automatic shared-snapshot invalidation (`c23a07c45d`, 2026-12-14)

`CoverageMap` tracks the shared file's (mtime, len) stamp
as of last load/persist. `maybe_auto_refresh()` reloads
when a peer has published (stamp differs), preserving
generation monotonicity (+1 over the pre-refresh value, so
execution-time generation compares observe the change);
corrupt peer snapshots fail closed with local state
untouched. `guard_global_statement` refreshes *before* the
emptiness check (peer-added bindings are caught too), and
`Statement::_step` calls `maybe_auto_refresh_global()` per
step (top-level only; fast paths: not shared → no stat,
stamp unchanged → one stat). `open_shared` captures the
stamp pre-load under flock so a racing publish is never
missed. Explicit `cov_share_refresh` remains available.

Evidence: unit `shared_auto_refresh_on_peer_publish`
(peer revocation auto-picked-up, stamp settles, corrupt →
Err with state intact) PASS, unit suite 11/11; two-process
CLI differential PASS (`raw/T25/cov-autorefresh-differential.log`):
long-lived process B never calls `cov_share_refresh`, yet
sees peer A's revocation (incomplete error) and restoration
(exact count) — A publishes via `:memory:` because B holds
the DB file lock. Mutation control executed: disabling
auto-refresh makes the revocation phase FAIL as expected
(`raw/T25/cov-autorefresh-mutation.log`). Integration 6/6.
Remaining open: within-step race only (documented above).

## AggFinal revalidation (`0dcc14303e`, 2026-12-14)

Step-entry (Init + per-step generation) checks cannot see
coverage revoked *during* a step's own scan. `op_agg_final`
now revalidates at finalization when guards are bound and
the coverage generation changed since the last finalize
check (cached in `ProgramState::coverage_finalize_gen`;
auto-refresh applied first), erroring incomplete-coverage
instead of emitting the finalized value. Window aggregates
(`op_window_value`) remain step-entry-checked only.
Test `test_cov_planner_guard_within_step_revocation`
revokes via `cov_reset()+cov_bind_table(...)` evaluated
inside the aggregate argument during the single finalizing
step; mutation control executed (check disabled → result
row emitted, test fails). Suites: integration 7/7, unit
11/11 (`raw/T25/t25-aggfinal-*.log`). Residual bound to a
sub-step race after the AggFinal check but before ResultRow
emission, where no user code can interleave in-process.

## Window-aggregate finalize revalidation (`63c368d018`, 2026-12-14)

The AggFinal check is extracted into
`coverage_revalidate_at_finalize` and called in
`op_agg_final` *before* window dispatch, so
`op_window_value` is covered by the same generation-gated
recheck. Test
`test_cov_planner_guard_window_agg_within_step` revokes
coverage via `cov_reset()+cov_bind_table(...)` inside the
window aggregate's argument during the finalizing step →
incomplete-coverage error instead of rows. Mutation
control executed (helper call disabled → result row
emitted, test fails). Suites: integration 8/8
(`raw/T25/t25-winagg-*.log`). Residual: sub-step race after
the finalize check, before ResultRow emission (no
in-process interleaving point).

## ResultRow emission revalidation (`0b4a19e066`, 2026-12-14)

Closes that residual: scalar `cov_*` calls in the
result-row expression can revoke coverage after AggFinal
passed but before the row is emitted, within the same
step. `op_result_row` now runs the same generation-gated
finalize revalidation (shared helper) before emitting;
incomplete coverage errors instead of returning the row.
Test `test_cov_planner_guard_resultrow_revocation` revokes
post-finalize via `cov_reset()+cov_bind_table(...)` in the
select expression. Mutation control executed and precise:
disabling only the ResultRow call (AggFinal check retained)
fails with a row emitted. Suites: integration 9/9, unit
11/11 (`raw/T25/t25-resultrow-*.log`). No in-process race
remains: after ResultRow the row has left the engine.
Guard chain is now compile → execution-start → per-step →
AggFinal/window-finalize → ResultRow.
