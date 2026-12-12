# T17 — Query fusion slice 1: boundary pins + advice-only workload linter

Status: REVIEW (diagnostics slice; automatic fusion explicitly not implemented — see deferrals). Independent review pending.

Branch: `t17-query-fusion` (`5571d4ea72` + `c2614749de`) on `integration` `eaf78042d2`; merged to `integration` (`032a73fbb6`). Worktree `wt/t17-fusion`. Goal `goals/T17-query-fusion.md` ("first provable private cases and diagnostics").

## Audit conclusion baked into the design

Cross-statement *data* reuse is unsafe on the current engine: neither the T15 plan-cache key (generation + schema cookies) nor any existing counter changes on DML/other-connection commits/rollback, and there is no cross-mode data version on the pin (T15 audit). Serving a hash-build/sorter built under snapshot S after an INSERT would silently return wrong aggregates with no execution-time backstop — the same failure class as the T10 dirty-publish BLOCK. Automatic fusion therefore needs a new snapshot/data-token design (IndexMethodSnapshotIdentity pattern + own-write visibility) and is deferred, not attempted.

## Slice 1 implementation

- **`core/workload_linter.rs`** (new, `pub mod`): `lint_workload(&dyn Dialect, &[&str]) -> WorkloadReport`. Parses only — never prepares or executes, so it cannot populate the plan cache or touch execution state. Groups SELECTs by (sorted read-table set via `AstVisitor`, GROUP BY expression rendering) into `SimultaneousAggregationCandidate` (same tables + same GROUP BY) and `RepeatedScanCandidate` (same tables, no GROUP BY) findings. Volatile statements (function-name check mirroring `Func::is_deterministic` false cases: random/randomblob, changes/total_changes/last_insert_rowid, date/time family, version functions, nextval/currval/setval), non-SELECTs, and parse errors are skipped and reported by index. `render_advice` produces plain-text recommendations.
- **Boundary tests** (`tests/integration/query_fusion.rs`, 7/7 PASS): hash-agg statement recomputes after reset+insert (and sorter path with env off); spilled hash state (500-group spill shape) does not survive DELETE+reset; plan-cache hits see fresh data with correct parameter rebinds; JSON documents are cleared on reset (new document value read); IVM materialized view reflects commits, not rollbacks; linter grouping/skip correctness; linter advice-only proof (plan-cache entries and row counts unchanged by linting).
- **Bench** (`benches/workload_fusion_benchmark.rs`, 200k rows, 5-query stats sequence): cache off 103.2 ms vs on 101.7 ms (quick mode) — prepare savings invisible at execute-dominated scale; recorded as baseline with **no improvement claim**.

## Deferred (explicit)

Automatic cross-statement fusion/widening and shared scans (needs the snapshot/data-token design above plus param/volatility exclusion and `TURSO_HASH_AGG` mode-in-key); L3 result caching (blocked on missing data version); sorter spill sharing (rejected — arena-pointer state, destructive consumption); hash-table allocation retention across reset (slice 2, bench-gated); `EXPLAIN WORKLOAD` SQL syntax (after the diagnostic API proves out); profiler-based admission (T16 BLOCKED); NedoBot replay acceptance (needs T22 corpus harness; synthetic fixtures used here).

## Evidence

- `reports/raw/T17/test-fusion3.log` (7 PASS), `bench-run.log`, `clippy.log`, `check2.log`.
- Commands: `cargo +1.88 test -p core_tester --test integration_tests query_fusion --locked`; `cargo +1.88 bench -p turso_benches --features bench --bench workload_fusion_benchmark --locked -- --quick`.
