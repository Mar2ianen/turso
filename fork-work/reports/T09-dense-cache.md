# T09 — Dense RAM prefix cache

Status: REVIEW (slice 1 standalone cache struct, unwired; review APPROVE-WITH-FIXES applied in `debe69bb93`).

Branch: `t09-dense-cache` = `a8c386255a` + `0e90c8aa68` + `debe69bb93`, stacked on `t08-matryoshka` tip `25d5133518` (which stacks on `t06-vector`). Worktree `wt/t09-densecache`. Base pin `0a340583ea`. Contract: `~/turso-work/AGENTS.md`, goal `goals/T09-dense-vector-cache.md`.

## Design (from audit)

Audit (read-only subagent) established the pin mechanics the cache must respect:

- PageCache capacity is in pages, not bytes; a dense prefix cache needs its own hard byte budget (never over-admit like the page cache soft limit).
- MVCC snapshot = `begin_ts`; WAL reader watermark = `(checkpoint_sequence, max_frame)` frozen at `begin_read_tx`. The engine already packages this as `IndexMethodSnapshotIdentity` in `core/index_method/mod.rs`; slice 1 mirrors it locally (`PrefixCacheSnapshot`) to keep the `vector` dependency direction clean.
- No `data_version`-style content counter exists on pin, so the cache mints its own generation, combined with the snapshot token. Slice-1 rule: exact snapshot match or miss (conservative; multi-version segments + LWM GC are slice 2).
- The FTS attachment pattern (`Arc<SegmentData>` immutable segments, `Mutex<SegmentByteCache>` LRU with byte budget, tx-private staging in the cursor) is the proven template.

## Slice 1 implementation

New `core/vector/dense_prefix_cache.rs` (wired like T08: `pub mod` under `bench`/`fuzz`, `pub(crate)` + `#[allow(dead_code)]` otherwise; zero SQL/index-method wiring):

- `Segment`: immutable, `Arc`-shared. Row-major AoS prefix `Vec<f32>` (`rows × k`) + SoA side arrays `rowids`, `prefix_norm_sq`, `total_norms`. `iter_prefixes()` for ordered scans; `get(rowid)` linear lookup.
- `DensePrefixCache`: `RwLock<VecDeque<Arc<Segment>>>` + saturating byte accounting, `AtomicU64` generation, hit/miss/admission/eviction counters.
- Staging: `stage()` validates norms (finite, non-negative; total norm rounded UP to f32 so T08 suffix bounds stay conservative), `publish()` bumps generation and appends, evicting whole segments from the front while over the hard budget; a single segment larger than the budget is rejected without evicting others. `discard_staged()` is the rollback path (staged data never visible). `invalidate_all()` bumps generation and drops all segments.
- Tokens: `{generation, snapshot, identity}` where identity = `{database_incarnation, index_runtime_id, schema_generation}` triple (never names). `get_prefix`/`segments_for_token` return miss/empty on any mismatch — never a stale serve.

## Tests

`core/vector/dense_prefix_cache.rs` unit tests, 4 PASS (`reports/raw/T09/test-dense-cache2.log`):

- stale generation and snapshot rejected (wrong Wal checkpoint seq, cross-mode Mvcc token, invalidate_all);
- discard_staged leaves published state untouched (generation unchanged);
- byte-budget eviction + oversize rejection (64 B budget; previous-generation tokens stale after publish);
- concurrent readers over a shared `Arc<Segment>` (std::thread::scope, 4 readers × 16 rows, no torn reads) + NaN norm rejected at stage.

## Bench (quick mode, release)

`benches/dense_prefix_cache_benchmark.rs`, 4096 rows × prefix 128 of 512-d (`reports/raw/T09/bench-run2.log`):

- cache prefix scan (ordered `iter_prefixes` + `prefix_cosine_f32`): **~367 µs** (1.43 Gelem/s);
- record-decode proxy (per-row owned-copy `Vector::from_slice_owned` + prefix cosine, no B-tree seek — an honest proxy, not the full toy-IVF path): **~580–643 µs across runs (582 µs run 2, 643 µs run 3 after review fixes; cache scan ~366–367 µs both runs).**

The first bench run used per-row `get(rowid)` (linear search) inside the scan and measured 2.22 ms — a quadratic artifact of the bench, fixed by `iter_prefixes()` in `0e90c8aa68` (first-run log `bench-run.log` retained).

## Review fixes (`debe69bb93`)

Independent review: APPROVE-WITH-FIXES (slice 1 unwired; wiring blocked until these landed). Applied: oversize publish no longer bumps generation (prior tokens keep serving) and `publish` returns `(token, admitted)`; module docs state epoch-replacement/FIFO semantics (no multi-segment LRU claim), publisher contract (committed rows only, unique rowids enforced at stage), and the Arc-holder revalidation contract; generation rechecked under the read lock (TOCTOU closed); stage rejects non-finite prefix coordinates, `prefix_norm_sq > total_norm^2` (1e-6 slack), and total norms overflowing f32; `prefix_norm_sq` now rounds DOWN (suffix-bound soundness) while totals round up. Tests: 5 PASS (`test-dense-cache4.log`) incl. identity mismatch, true FIFO eviction, oversize-preserves-prior, stage rejections, concurrent publish/readers asserting exact row data. Remaining slice-2 gates: epoch redesign decision for incremental publishes, real tx-hook rollback tests, `prefix_len` consumer check (documented).

## Limitations / deferred

- Unwired: no index-method/SQL path populates or reads the cache yet. Wiring (attachment field, lifecycle hooks: stage at statement commit, discard on rollback) is slice 2.
- Single-generation semantics: every publish bumps the generation, so segments from earlier publishes become unreachable (conservative; multi-version retention keyed by snapshot + LWM GC is slice 2).
- NaN/Inf inside prefix coordinates are not rejected at stage time (only total_norm is validated); admission from storage rows cannot produce them in practice, but the slice-2 wiring should decide.
- Exact-snapshot validity can thrash with many concurrent MVCC readers at different `begin_ts`; WAL checkpoint-sequence changes invalidate across checkpoints (perf-only false misses).
- TurboQuant prefixes out of scope (global rotation); f32 prefixes only.
- Global multi-DB RAM budget registry deferred (Weak-keyed registry precedent exists in `DATABASE_MANAGER`/`CUSTOM_COLLATIONS`).

## Evidence

- `reports/raw/T09/test-dense-cache2.log`, `bench-run.log` (first, quadratic), `bench-run2.log`, `bench-check.log`, `clippy.log`, `fmt.log`.
- Commands: `cargo +1.88 test -p turso_core --lib --locked dense_prefix_cache`; `cargo +1.88 bench -p turso_benches --features bench --bench dense_prefix_cache_benchmark --locked -- --quick`; shared target, `CARGO_BUILD_JOBS=4`.
