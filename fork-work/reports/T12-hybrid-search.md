# T12 — Hybrid search (BM25 + dense RRF) slice 1

Status: REVIEW (SQL-level RRF recipe; review APPROVE-WITH-FIXES applied). Not VERIFIED: weighted fusion, prefiltering/pushdown, adaptive Top-K, unified planner/cost paths, and RuBQ/NedoBot corpus benches from the goal remain deferred (below).

Branch: `t12-hybrid-search` = `e519e9fead` + `7e77ff3db6` on `integration` `05dde7a8bb`; merged to `integration` (`eb9fba94fd`). **Zero core changes** (`git diff 05dde7a8bb..HEAD --stat`: tests + sqltest + manual only). Worktree `wt/t12-hybrid`. Goal `goals/T12-hybrid-search.md`.

## Slice 1: documented SQL RRF recipe

Hybrid retrieval is composed in plain SQL from the two existing index-method patterns, kept in their exact required shapes:

```sql
WITH fused AS (
  SELECT id, SUM(1.0/(60+rank)) AS rrf FROM (
    SELECT id, ROW_NUMBER() OVER (ORDER BY score DESC, id ASC) AS rank FROM (
      SELECT id, fts_score(body, ?) AS score FROM docs
      WHERE fts_match(body, ?) ORDER BY score DESC, id ASC LIMIT 100)
    UNION ALL
    SELECT id, ROW_NUMBER() OVER (ORDER BY d ASC, id ASC) AS rank FROM (
      SELECT id, vector_distance_cos(emb, ?) AS d FROM docs
      ORDER BY d ASC LIMIT 100)
  ) GROUP BY id)
SELECT d.*, f.rrf FROM fused f JOIN docs d ON d.id = f.id
ORDER BY f.rrf DESC, f.id ASC LIMIT 10;
```

Contract (manual section added in `docs/manual.md`):

- Both branches read under the same statement snapshot; updates/deletes sync both.
- Exact+exact indexes ⇒ exact RRF@K (branch LIMITs are user-declared); dense `WITH (oversample, prefix)` ⇒ approx dense branch, disclosed in EQP as `(approx)`.
- No predicate pushdown into either TopK: dense extra WHERE rejects the pattern (scan+sort, filter before LIMIT — pinned by test); BM25 extra WHERE drops composite TopK to stream+sorter with residual filter (pinned actual behavior). Dense `OFFSET` falls back to scan+sort.
- One-modality rows contribute only that rank; NULL body never matches BM25; NULL embedding errors the dense branch (scalar parity).

## Tests (9/9 PASS, `reports/raw/T12/test-hybrid6.log`)

- **Oracle equivalence**: recipe == Rust-computed RRF oracle (ids, order, scores within float tolerance) on a crafted 60-row corpus. Scope note from review: the BM25 side of the oracle uses the same indexed query shape (a `NOT INDEXED` BM25 oracle is impossible — `fts_score` requires a selected FTS pattern), so fusion composition is proven independently while BM25 ranking correctness rests on T11's composite tests; the dense side oracle is a genuine `NOT INDEXED` scan.
- **EQP**: both inner steps show `QUERY INDEX METHOD fts` / `QUERY INDEX METHOD toy_vector_dense`.
- **Negative shapes**: dense OFFSET (no index step, correct results), dense extra WHERE (fallback + oracle), BM25 extra WHERE (residual filter + oracle, composite TopK dropped).
- **Sync**: UPDATE both modalities ⇒ updated row ranks first; DELETE ⇒ absent everywhere.
- **NULL parity**: NULL-body row reachable via dense only with exact `1/61` contribution; NULL embedding errors, recovery after delete.
- **MVCC**: reader snapshot stable across a concurrent writer commit touching both modalities; post-rollback read sees the commit (non-vacuous).
- `sqlite/conformance/turso-sqltests/hybrid.sqltest`: 2 tests PASS under `make -C sqlite/conformance run-rust` (the same run shows 14 pre-existing snapshot-drift failures in `sqlite-sqltests/snapshot_tests/*`, unrelated — core diff is empty).

## Deferred (goal items not in slice 1)

Unified retrieval planner/cost paths, weighted score fusion (needs a normalization spec; RRF is scale-free), prefiltering/shared candidate sets, predicate pushdown, adaptive Top-K, threshold algorithms/early termination, `toy_hybrid` index method (slice-2 candidate), RuBQ/NedoBot corpus evaluation (NDCG/MRR/recall curves; lab text DBs exist, id alignment with vector dumps must be verified before use).

## Evidence

- `reports/raw/T12/test-hybrid6.log` (9 PASS), `test-hybrid-final.log` (8 PASS pre-fix), `sqltest-hybrid2.log` (hybrid.sqltest 2 PASS; 14 unrelated snapshot failures), `audit-spice-probe.log` (T23-era, retained there).
- Commands: `cargo +1.88 test -p core_tester --test integration_tests test_hybrid --locked`; `make -C sqlite/conformance run-rust ARGS='turso-sqltests/hybrid.sqltest'`.
