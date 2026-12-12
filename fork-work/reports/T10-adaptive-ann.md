# T10 — Adaptive ANN planner (toy_vector_dense slice 1)

Status: REVIEW (slice 1; review BLOCK B1 fixed in `cb74bdffe7` — see below).

Branch: `t10-ann-planner` = `51666859cc` + `841474e103` + `cb74bdffe7`, stacked on `t09-dense-cache` (`debe69bb93`, which stacks T08 on T06). Merged into `integration` at `05dde7a8bb` (12/12 dense tests pass there). Worktree `wt/t10-ann`. Base pin `0a340583ea`. Goal `goals/T10-adaptive-ann.md`.

## Audit summary (design inputs)

- Planner recognition for index methods already exists (`try_match_index_method_pattern`, single-table fast path + join DP with `estimate_cost`); no optimizer changes needed. Toy IVF precedent: patterns + materialized results + exact rerank returning exact distances.
- Exactness contract (fork contract: never silently substitute approximation): exact by default; approximation only via explicit index `WITH` options; reported distances always exact; EQP discloses approx mode; `NOT INDEXED` escape hatch; OFFSET/WHERE/GROUP BY/DISTINCT fall back to scan+sort.

## Implementation

New `core/index_method/toy_vector_dense.rs` (`toy_vector_dense`):

- Patterns (both argument orders): `vector_distance_cos` ASC, `vector_distance_l2` ASC, `vector_distance_dot` DESC, each `ORDER BY distance <dir> LIMIT ?`. `results_materialized: true`, `TransactionalBackingStore`, no backing btree (derived RAM state only). Registered as a builtin index method in `core/ext/mod.rs` next to toy IVF.
- Cursor is an IO step machine modeled on toy IVF: parse registers (pattern idx → metric credibly distinguishes cos/l2/dot), validate token, consult the T09 `DensePrefixCache` held by the attachment (256 MiB budget). Cache hit → rank candidates from segment rows. Miss → build scan of the main table (snapshot-promoted cursor), stage + publish, then rank from build rows. Rerank seeks each candidate and scores with the exact scalar distance functions; final order (distance asc / dot desc, rowid tie-break), truncated to LIMIT. `query_column` returns the exact distance.
- Snapshot token captured at `open_read` from `IndexMethodContext` (WAL `(checkpoint_sequence, max_frame)` or MVCC `begin_ts`; identity = database incarnation + index runtime id + schema generation). Any write through the cursor invalidates the cache epoch (`insert`/`delete` → `invalidate_all`); rebuild is lazy under the reader's snapshot. Cache miss degrades to the storage scan inside the cursor.
- WITH options: `oversample` (absent/0 = exact; N>0 = approx candidate multiplier), `prefix` (default 128, clamped to dims when not explicit; explicit `prefix > dims` is an error). Approx candidates = `max(limit, limit*N)` by prefix score (cos → prefix cosine, dot → prefix dot, l2 → negated prefix squared distance), ties by rowid.
- `estimate_cost` implemented (candidate-count based) so the join DP can select the method; exact mode costs ~full scan, approx mode costs the candidate set.
- EQP disclosure: new `IndexMethodAttachment::eqp_suffix` default (`""`); dense attachment returns `" (approx)"` in approx mode; `core/translate/eqp.rs` appends it (`QUERY INDEX METHOD toy_vector_dense (approx)`).
- Error parity with scalar path: NULL/non-blob stored values → `ConversionError("Invalid vector type")`; dimension mismatch → `"Vectors must have the same dimensions"`; non-`Float32Dense` stored/query → `"Vectors must be of the same type"`. NULL rows are **not** silently skipped.
- `DensePrefixCache` gained a `Debug` impl (attachment trait bound).

## Review BLOCK B1 fix (`cb74bdffe7`)

Independent review found a silent-wrong-results hole: a segment built from uncommitted writes inside a WAL write transaction was published under the last-committed snapshot token, poisoning post-ROLLBACK readers. Fixed by capturing `transaction_mode` at `open_read` and skipping publish unless `Read`, plus rollback/savepoint/abort hooks invalidating the cache. Regression tests reproduce the exact scenario (WAL DELETE/INSERT inside tx, MVCC savepoint): they fail with both protections disabled (`[[2]]` vs `[[1]]`, `test-b1-without-fix3.log`) and pass with the fix. Also landed: per-metric/reversed-arg EQP asserts, integral-real LIMIT cast, BuildRead-missing-row = Corrupt, predicate-path EQP suffix, manual Float32-blob-only restriction. 12/12 PASS (`test-dense7.log`).

## Tests (12/12 PASS, `reports/raw/T10/test-dense7.log`)

- exact-by-default equals `NOT INDEXED` scan+sort (ids and distances) for cos/l2/dot;
- EQP positive (`QUERY INDEX METHOD toy_vector_dense`), own-row-arg negative, OFFSET fallback negative;
- approx: EQP shows `(approx)`, recall@10 ≥ 8/10 vs exact on a clustered corpus, every reported distance equals the exact scalar distance for that row;
- cache hit/miss/update equality, rollback restores previous nearest;
- ties by rowid; NULL row errors; dims-mismatch error text;
- MVCC: inside-tx update visible, rollback restores;
- join EQP picks the method in approx mode via the cost model.
Existing vector index tests still pass (14/14 `test_vector*`, `test-vector-all.log`).

Caught during development: an early version of the test setup skipped `CREATE INDEX` for the default case (two tests were vacuous scan-vs-scan passes); fixed and re-verified with EQP assertions.

## Bench (quick mode, release, 20k×384)

`benches/toy_vector_dense_benchmark.rs` (`bench-run3.log`):

- exact indexed: **16.5 ms** vs exact scan (`NOT INDEXED`): **15.2 ms** — exact mode is currently *slower* (CIs disjoint): rerank uses per-candidate eq-only seeks vs sequential scan. No exact speedup is claimed; fixing this needs the cos/l2 prefix bound (deferred) or scan-style rerank.
- approx indexed (oversample=10, prefix=128): **3.18 ms** (−79% vs scan; bench asserts no recall — recall evidence is the clustered-corpus test).

## Limitations / deferred

- Jaccard not included (scalar jaccard is sparse-only); Float8/1bit vectors error (dense f32 only).
- Single-segment cache (T09 epoch semantics); multi-version retention/LWM GC is T09 slice 2.
- No cos/l2 ExactBounded prefix bound (dot-only cascade bound from T08 not wired into the method yet); approx mode is heuristic with measured recall, exact mode reranks everything.
- PRAGMA per-connection oversample override deferred (WITH options are the slice-1 surface).
- Real-corpus recall curves (Gemma512 dump through SQL) not yet run — slice-2 bench.

## Evidence

- `reports/raw/T10/test-dense4.log` (8 PASS), `test-vector-all.log` (14 PASS), `bench-run3.log`, `clippy.log`, `fmt.log`, `check6.log`.
- Commands: `cargo +1.88 test -p core_tester --test integration_tests test_vector_dense --locked`; `cargo +1.88 bench -p turso_benches --features bench --bench toy_vector_dense_benchmark --locked -- --quick`; shared target, `CARGO_BUILD_JOBS=4`.
