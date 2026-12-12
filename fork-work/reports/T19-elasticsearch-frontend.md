# T19 — Elasticsearch-compatible HTTP frontend slice 1

Status: REVIEW (opt-in crate implemented; review BLOCK fixed in `3ee1066e49`). Aggregations, hybrid query+knn, per-field analyzers, approx dense, TLS, and per-item bulk errors remain deferred (below).

Branch: `t19-elasticsearch-frontend` (`f65233ce40` + `3ee1066e49`), merged to `integration` (`eaf78042d2`). Worktree `wt/t19-es`. Goal `goals/T19-elasticsearch-frontend.md`.

## Implementation

New crate `elasticsearch/` (`turso_search_http` lib + `tursodb-search-http` binary), workspace member but **not** in `default-members` (opt-in component per acceptance). Zero `core/` diff; no new third-party deps (serde/serde_json/turso_core/turso_sqlite from the workspace set). Hand-rolled HTTP/1.1 (Content-Length only, 32 KiB header cap, 16 MiB body cap, chunked → 400) over std threads with **one serialized connection mutex held across each whole handler call**; loopback bind by default; optional bearer token via `--token-env` (fail-closed: unset/empty variable or missing flag value refuses startup).

Endpoints: `PUT /{index}`, `PUT|GET /{index}/_mapping` (type whitelist text/keyword/long/integer/float/double/boolean/dense_vector, ≤1 dense field, no mapping mutation after docs), `PUT|GET|DELETE /{index}/_doc/{id}`, atomic `POST /{index}/_bulk` (NDJSON index/create/delete, two-phase validate-then-apply in one transaction), `POST|GET /{index}/_search`:

- `match_all`, `match` (single field, OR/AND operator, Tantivy-escaped terms), `term`/`range` (exact `json_extract` predicates), `bool` (`must`/`filter` combined; `must_not` over term/range; `should` rejected in slice 1), `query_string` subset (terms/phrases/AND/OR/NOT; fuzzy/wildcard/regex/boost/field-prefixes rejected), single-field `sort` (document field or `_score`), `from`/`size` (window ≤ 10000, checked arithmetic), exact `knn` over the mapped dense field (`num_candidates` rejected — never silently approximate; `_score = 1/(1+distance)`).
- Unsupported clauses (`aggs`, `highlight`, `_source`, `post_filter`, `suggest`, `script_fields`, bool.should, knn+query/sort combos, deep pagination with a match query) are explicit ES-shaped 400s naming the clause. Errors use the ES envelope (`index_not_found_exception` 404, `parsing_exception`/`mapper_parsing_exception` 400, `version_conflict_engine_exception` 409, `security_exception` 401).

Key planner-shape findings baked into the translator: FTS pattern matching requires **identical literal expressions** for `fts_score`/`fts_match` (two distinct `?` placeholders reject the pattern), `COUNT(*) OVER()` in the select list breaks it (total is therefore counted in the same read transaction), and `OFFSET` rejects composite TopK (dense branch falls back to scan+sort correctly; match+deep-pagination is rejected explicitly in slice 1).

## Tests (14/14 PASS)

Unit (6): index-name rules, 401 unauthenticated, missing-index 404, aggs 400, truncated-bulk atomicity (zero docs after rollback), knn exact + `num_candidates` rejection, bulk+match oracle order.
API (8): term/range/bool oracles, pagination disjointness + total, field sort, query_string subset + fuzzy/wildcard/field-prefix rejections, window cap, match+term residual, `_score` sort (with match OK, without match 400), highlight rejection, `from` overflow → 400 (no panic), create-conflict 409, persistence across reopen, **concurrent socket serialization regression** (reader thread never observes partial bulk or transaction errors), **missing token env fails startup**, real-socket smoke (PUT → bulk → search over TCP). Logs: `reports/raw/T19/test12.log`, `clippy3.log`.

## Bench (socket, release, this host)

`elasticsearch/bench_socket.py` (5,000 docs in 10 bulk requests of 500): bulk **7.6 s (657 docs/s)**; 100 match searches **p50 2.5 ms / p95 2.7 ms**. Single serialized connection; no comparative claim vs Elasticsearch is made. (The script's `db_bytes` field counts only the main DB file before WAL checkpoint — not cited.)

## Review BLOCK fix (`3ee1066e49`)

Independent review BLOCKED the first commit: (1) the main mutex was dropped before `handle()` ran (cloned Arc inside a temporary lock), breaking serialization; (2) `--token-env` with an unset variable failed open; (3) `highlight` silently ignored, `knn.field` unvalidated, knn+query/sort silently dropped, `_score` sort without match produced a generic 500, knn empty-page total was 0, and `from+size` could overflow. All fixed with regression tests listed above (concurrent socket test, token-env spawn test, overflow test).

## Deferred / deviations (documented in manual compat table)

Aggregations; hybrid `query`+`knn` (RRF recipe exists in SQL, translation deferred); per-field analyzers inside one JSON document (whole-doc FTS scope); approximate dense (`num_candidates`); `_source` filtering; scroll/PIT; TLS/roles (loopback + optional token only); chunked streaming; per-item bulk errors (slice-1 bulk is atomic — stricter than ES); mapping evolution after docs; MVCC mode for index methods (core limitation); Lucene-identical scoring (Tantivy BM25 values differ; ordering deterministic).

## Evidence

- `reports/raw/T19/test12.log` (14 PASS), `clippy3.log`, `bench-socket.log`, `build-release.log`.
- Commands: `cargo +1.88 test -p turso_search_http --locked`; `cargo +1.88 clippy -p turso_search_http --all-targets --locked -- -D warnings`; `python3 elasticsearch/bench_socket.py` (needs release binary running per script).

## Aggregations slice (follow-up)

`aggs`/`aggregations` now supported single-level over the _search filtered set (same read transaction): `terms` buckets (size ≤10000, `_count`/`_key` order with the named criterion primary, `min_doc_count`, `missing`, `sum_other_doc_count`) and metric `avg`/`sum`/`min`/`max`/`value_count` (`sum` over empty set = 0.0 per ES). Nested aggs, unknown agg types/options, invalid order directions, and knn+aggs are explicit 400s. Review APPROVE-WITH-FIXES items (order semantics, silent-default validation holes, empty-aggs response shape, schemaless caveats in the manual table) fixed with regression tests; 16/16 crate tests PASS (`reports/raw/T19/test-agg-final2.log`).

## Hybrid query+knn slice

Combined `_search` with both `query` (match/query_string) and `knn` now executes the T12 RRF recipe as one SQL statement (both branches keep their exact index-method pattern shapes in subqueries; outer CTE fuses ranks, late-materializes `_source` via join). `_score` is the RRF score; `hits.total` is the fused candidate count. Branch depth = `knn.k` widened to `from+size` (window-capped). `knn`+`sort`/`aggs` remain explicit 400s; hybrid with non-match queries is rejected. Oracle test compares fused ids/order/scores against RRF of the two public-API branch lists. 17/17 crate tests PASS (`reports/raw/T19/test-hybrid2.log`).

## Hybrid review fixes

Review APPROVE-WITH-FIXES applied: empty hybrid pages (from beyond end / size=0) recount the fused union instead of total 0 (mirrors knn-only fallback); explicit `knn.k=0` honoured as empty in both paths; manual qualifications added (branch depth = max(k, from+size) capped at 10000 on both branches, match/query_string required, residuals filter the BM25 branch only, total is the branch-truncated union). Regression tests added; 18/18 PASS (`reports/raw/T19/test-hybrid-final.log`).
