# T15 — Semantic cache (plan cache slice 1)

Status: REVIEW (slice 1 opt-in plan cache; review APPROVE-WITH-FIXES applied in `d6a13f2f86`).

Branch: `t15-semantic-cache` = `866ebce3cf` + `0ac03a356f` (stray-file removal) + `d6a13f2f86` (review fixes), on pin `0a340583ea` — note: implemented directly on pin per audit design ("design on pin must not depend on T14 branch"); canonicalization seam becomes fold-normalized once T14 integrates. Worktree `wt/t15-semantic`. Goal `goals/T15-semantic-cache.md`, contract `~/turso-work/AGENTS.md`.

## Audit findings (load-bearing)

- Core has **no** plan cache on pin: `Connection::prepare` always recompiles. The only real program caches are sdk-kit's unbounded exact-SQL `prepare_cached` (above core) and the per-connection `MaintenanceProgramCache` (IVM) — the template copied here.
- Correctness of plan reuse is mostly solved by existing mechanisms: per-DB schema-cookie `Insn::Transaction` checks at execution (`SchemaUpdated` → reprepare) and `PrepareContext{generation}` snapshotted at build.
- No usable cross-mode data version exists on pin (`PRAGMA data_version` unimplemented; header `change_counter` has no writer) → L3 result caching is **not** safe in slice 1; deliberately deferred.
- Two translate-time setters did **not** bump the prepare-context generation — a pre-existing reprepare hole: `set_count_changes` and `set_dml_require_where`. Slice 1 closes it (below).

## Slice 1 implementation

- New `core/plan_cache.rs`: bounded per-connection cache of finished `Arc<PreparedProgram>` values. Key = `(format!("{:?}", Cmd)` exact parsed AST, `prepare_context_generation`, per-DB schema cookies (main/temp + loaded attached schemas), dialect name). LRU by insertion order; bounds 128 entries / 8 MiB estimated bytes; single oversized entries not inserted. Hits additionally require `program.is_compatible_with(connection)`; stale-context entries are dropped and recompiled.
- Lookup/insert inside `Connection::compile_cmd`, after `maybe_update_schema()`, only for `origin == Root` plain `SELECT/INSERT/UPDATE/DELETE`; everything else (EXPLAIN, DDL, PRAGMA, internal origins) bypasses with a counter. Lookup lock is brief and released before `translate`.
- Opt-in: `DatabaseOpts.enable_plan_cache` / `with_plan_cache(bool)` (default false), plus `Connection::set_plan_cache_enabled` for tests/harness. `Program::from_prepared(arc.clone())` on hit — never a deep `PreparedProgram` clone. Parameters are never part of the key (values bind per statement).
- **Prerequisite fix:** `set_count_changes` and `set_dml_require_where` now bump the prepare-context generation. Fail-without-fix evidence: `reports/raw/T15/test-without-fix.log` — with the bumps removed, `plan_cache_count_changes_and_require_where_bump_generation` fails (0 rows where 1 expected).
- Counters: hits/misses/inserts/evictions/bypassed/entries/est_bytes via `Connection::plan_cache_stats()`.

## Tests

`tests/integration/plan_cache.rs` (registered in `tests/integration/mod.rs`), 7 PASS (`reports/raw/T15/test-plan-cache2.log`):

- hit + parameter rebind (int, then NULL through the cached plan);
- DDL invalidation (drop/recreate same-name table: stale column errors, not served);
- rollback schema-cookie reuse (DDL in tx, rollback, recreate different shape);
- count_changes / dml_require_where generation flips;
- volatility freshness (`randomblob` differs per execution through a cached plan);
- no error caching; EXPLAIN bypass counted;
- eviction bound (200 distinct statements → entries ≤ 128, evictions > 0).

## Bench (quick mode, release)

`benches/plan_cache_benchmark.rs`, seeded 10k-row `events` table, prepare-only and prepare+execute (`reports/raw/T15/bench-run2.log`):

- prepare: **15.9 µs off → 10.9 µs on** (~1.5×);
- prepare+execute: 440 µs off → 430 µs on;
- stats after on-run: 16637 hits / 1 miss / 1 insert.

Lookup is post-parse, so parsing still dominates prepare latency; a pre-parse L0 fast path is deferred pending a parse-vs-translate cost split.

## Review fixes (`d6a13f2f86`)

Independent review: APPROVE-WITH-FIXES (no silent-wrong-results hole; execution-time cookie backstop verified). Applied: **F1** cookies now include attached-catalog ids via a fallible lookup (previously only lazily staged schemas — plain `SELECT FROM aux.t` was keyed without aux's cookie); **F2** fallible cookie lookup (detach race no longer panics) and temp cookie `0` without constructing an empty temp schema per prepare; **F3** generation+cookies rechecked immediately before insert; **F4** tests added: attached same-connection DDL misses (hits unchanged — discriminating), attached other-connection DDL correct results, EXPLAIN QUERY PLAN bypass, INSERT..SELECT / UPDATE..FROM hits, temp-table reuse. 12/12 PASS (`test-plan-cache4.log`).

## Limitations / deferred

- Exact-AST keying only: whitespace/quote variants hit (same parse tree); `1+2` vs `3` and case variants miss (safe misses). Fold-normalized canonicalization lands with T14 integration via the identity `canonicalize` seam.
- No L3 result containment (no data version on pin), no L4 shared intermediates (T17 territory), no L5 workload sequences — explicitly deferred with reasons in the audit.
- ANALYZE stats changes do not bump generation by design (plan choice only; stale-stats plans remain correct).
- sdk-kit `prepare_cached` remains unbounded above core; capping/delegating it is a follow-up decision.
- Default-on deferred until adversarial suite + soak.

## Evidence

- `reports/raw/T15/test-plan-cache2.log` (7 PASS), `test-without-fix.log` (fail-without-fix), `bench-run2.log`, `bench-check.log`, `clippy.log`, `fmt.log`, `check3.log`.
- Commands: `cargo +1.88 test -p core_tester --test integration_tests plan_cache --locked`; `cargo +1.88 bench -p turso_benches --features bench --bench plan_cache_benchmark --locked -- --quick`; shared target, `CARGO_BUILD_JOBS=4`.
