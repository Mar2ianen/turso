# T00 — Baseline / CI: report

Status: VERIFIED after fixes from independent review (see Review findings
item 4); integration SHA is recorded in AUDIT-QUEUE.md coordination log.
Branch: `t00-baseline` from fork `main` `0a340583eabbfeaea1f64c63290f85ec62b64173`.
Worktree: `/home/arch/turso-work/turso` (canonical fork clone; the older
`/home/arch/turso-nedobot-lab/src/turso` clone is a legacy lab checkout).
No algorithms changed in T00.

## Pins (see fork-work/BASELINE.md)

- Fork main `0a340583ea` (2026-12-05); upstream main at pin time
  `ee3c805b1f` (2026-12-12, verified by fetch + `ls-remote`).
  Fork is 689 behind upstream, 0 ahead.
- Toolchain: repo-pinned Rust 1.88.0. Machine default 1.95.0 is not used
  inside the repo (rustup auto-selects 1.88 via `rust-toolchain.toml`).
- Hardware: Ryzen 5 5600X (12 threads, AVX2+FMA, no AVX-512), 15 GiB RAM.
- Disk: 68G free at pin time → 55G free after T00 builds (`df`, 2026-12-11).
  Shared target `~/turso-work/.shared-target` = 13G at commit time.
- Budgets: one shared `CARGO_TARGET_DIR`, `CARGO_BUILD_JOBS=4`,
  stop-and-report below 20G free.

## Baseline checks actually run (raw logs in reports/raw/)

| Check | Command | Result |
|---|---|---|
| fmt | `cargo +1.88 fmt --check` (+ fuzz/) | PASS (exit 0), `T00-fmt.log` |
| workspace check | `cargo +1.88 check --workspace --exclude memory-benchmark --locked` | PASS (exit 0), `T00-cargo-check-workspace-excl.log` |
| workspace check incl. memory-benchmark | `cargo +1.88 check --workspace --locked` | FAIL at baseline (exit 101): `#[global_allocator]` conflict in `memory-benchmark` bins `fts-memory`, `memory-benchmark`, `mvcc-row-memory` (`T00-cargo-check-workspace-incl.log`). CI mostly excludes this package (`default-members` excludes `perf/memory`; nextest/clippy exclude explicitly; `codspeed-memory.yml` builds it separately). Known baseline defect, not fixed in T00 |
| bench compile | `cargo +1.88 check -p turso_benches --benches --locked` | PASS (1 pre-existing warning in `fts_benchmark`), `T00-bench-check.log` |
| unit tests (subset) | `cargo +1.88 test -p turso_core --lib vdbe::` | PASS 270/270, `T00-test-core-vdbe-subset.log` |
| unit tests (ast) | `cargo +1.88 test -p turso_ast` | PASS but 0 tests exist — not counted as evidence |
| integration (one) | `cargo +1.88 test -p core_tester --test integration_tests test_rewrite_view_sql_select_table_branch` | PASS 1/1 (2544 filtered out), `T00-test-integration-one.log` |
| differential smoke | `scripts/diff.sh "SELECT 1+2;" t00-smoke-arith`; `scripts/diff.sh "CREATE TABLE t(x); INSERT INTO t VALUES(1),(2),(3); SELECT sum(x) FROM t;" t00-smoke-agg` | PASS x2 (stdout parsed; script always exits 0), `T00-diff-smoke.log` (commands recorded in log) |

Not run, with reasons: nextest (not installed), `make test` (needs `uv`,
absent), clippy `--all-features` workspace (RAM/time; run per-task),
full simulator/fuzzer matrix (deferred to tasks that change code),
release/bench-profile builds (disk).

## Historical SHAs (T00 goal list) — status per patch

All 9 exist on fork branches (verified `cat-file` + `branch --contains`
in this clone; none merged to any main, none auto-merged).
"exists" only — applies/builds/tests per patch are NOT yet verified.

| SHA | Branch (fork) | Subject | Base |
|---|---|---|---|
| `c455f9b` | `storage/streaming-commit` | wal: bound page payload | upstream `0cda97cf` |
| `0c5bbdd` | `fts/russian-tokenizer` | fts: Russian Snowball tokenizer candidate | `7097e83` |
| `14936cc` | `fts/composite-top-k` | fts: rowid tie order in Top-K | `7097e83` |
| `951e7d3` | `fts/segment-merge` | fts: bounded k-way segment merge | child of `14936cc` |
| `962c9bb` | `execution/hash-memory-accounting` | DISTINCT memory estimator (failed candidate, preserved) | `ca7c4b4d` |
| `365629c` | `research/t17-distinct-evidence` | T17 DISTINCT/aggregation evidence (31 files) | upstream `0cda97cf` |
| `396a93d` | `research/indexed-jsonb` | indexed JSONB prototypes+evidence (57 files) | upstream `0cda97cf` |
| `00c65c4` | `research/byte-length-audit` | UTF-8 byte length/offset audit | upstream `0cda97cf` |
| `067e284` | `verification/wal-sync-error` | WAL sync-error model (child chain from `quint-wal-model` `98b7a7f`) | `98b7a7f` |

Labels in the goal file are leads: `365629c` is evidence, not the
GROUP BY impl (impl tip is `group-by-hash-aggregation` branch);
`067e284` "Quint" is a WAL model commit atop the Quint branch.

## Preservation of local-only work (done in T00)

The legacy lab clone had work present nowhere else. In T00:

- Pushed to fork: `preservation/t16-pr-latest-local` (`ea2fbcc11`),
  `preservation/t16.3-release-local` (`86da057ec`),
  `preservation/patched-eed0c60` (`eed0c60f2`) — verified by ls-remote.
- Exported uncommitted diffs to `~/turso-work/preserved-patches/`
  (outside repo): src-turso ru_stem, t16.3 simulator, t17 hash_table,
  t18 FTS x2, t16 clean-pinned (80K); plus 7 NedoBot importer variants
  (`src/nedobot` + 6 `build-cache/nedobot-*-src-v1` trees, ~235K).
  No lab files deleted.
- Push-rights proof: HTTPS push to fork succeeded (gh account `Mar2ianen`,
  token scopes include `repo`; fork permissions via API: push+admin true).
  SSH to github.com has no key — HTTPS via `gh` credential helper is the
  working channel.

## Review findings (subagents, this session)

1. Architecture/CI audit: do not author new CI; document existing
   `.github/workflows/rust.yml` matrix + local equivalents. Done as
   `fork-work/FEATURE-MATRIX.md`. `AGENTS.md`≡`CLAUDE.md` (symlink) —
   fork overlay appended once, kept in sync by symlink.
2. SHA audit: all 9 SHAs alive as fork branch tips (2026-12-06
   preservation commits); none present in the nedobot-lab clone's object
   store at audit time (that clone had not fetched fork refs; since T00
   preservation pushes it now has `fork`/`preservation/*` refs).
   Canonical clone is now `~/turso-work/turso`.
3. Lab audit: ~57G of lab disk is regenerable `target/`+build-cache;
   unique content is small (dirty diffs, preserved above; inputs kept:
   lab `db/` 8.5G corpus DBs, `models/` 1.7G, `ml/data/miracl-ru` 7.1G).
   Numbering collision: lab `bench/t16|t17|t18` are old IDs (= new T01/T02/T11).
4. Independent final review (subagent, 2026-12-11): APPROVE-WITH-FIXES.
   Verified pins, all SHA subjects/counts, every log number, no algorithm
   changes, preservation pushes. Required fixes applied: `.gitignore`
   exception so `reports/raw/*.log` are tracked (verified via
   `git ls-files` after staging), review recorded here, shared-target
   size corrected to 13G, workspace-incl failure log cited with all
   3 failing bins and CI qualification, fmt/diff logs expanded with
   exact commands/SQL (rerun appended), stale lab-clone wording fixed.
   Deviation accepted explicitly: no new CI workflow or benchmark
   scripts were authored in T00; existing CI is documented in
   FEATURE-MATRIX.md and bench compile is verified. Authoring new CI
   is deferred until a fork push trigger is verified to run it.

## Blockers / next

- `memory-benchmark` global_allocator conflict at baseline (mostly CI-excluded, see table).
- `cargo-nextest`, `uv` absent — CI-parity claims limited to commands above.
- Disk 55G free and falling with builds; reclaim lab `target/` dirs only
  after preservation (patches+branches now saved for the turso trees).
- Next tasks ready after T00 VERIFIED: T01 (WAL, from `c455f9b`),
  T11 (FTS, from `14936cc`/`951e7d3`/`0c5bbdd`), T02/T03/T04/T05/T06/T13/T14/T21
  (all depend only on T00). Sequence by queue dependencies, worktree per task.
