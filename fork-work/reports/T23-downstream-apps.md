# T23 — Downstream real-application benchmarks

Status: REVIEW (slice 1: Toasty, Burn, Readest-engine-shapes, Cognee stage 0+1 measured; independent review pending).

Branch: `t23-downstream-apps` on `t00-baseline` `908241a5af`. Worktree `wt/t23-downstream`. Harness: `fork-work/bench/downstream-apps/` (`run_bench.py` round-robin runner, per-app specs). Goal: measure this fork inside **real open-source apps that embed Turso**, changing only the engine.

## Arms and pins

| Arm | Engine |
|---|---|
| `app-pinned` | exact version the app pins today |
| `upstream-pin` | upstream Turso code at fork baseline pin `0a340583ea` (main clone `turso` on `t00-baseline` is pin code plus fork-work docs only) |
| `fork-integration` | fork `integration` branch `8643744a0c` |
| `fork-hashagg` (Toasty only) | fork-integration with `TURSO_HASH_AGG=1` |

Host: Ryzen 5 5600X (no AVX-512), 15 GiB RAM, Arch Linux. Downstream builds used host rustc 1.95.0 uniformly (Toasty requires ≥1.95; turso fork code additionally verified on pinned 1.88 in-tree). Python arms used CPython 3.11 via uv. Disk guard: builds stopped if free space < 20 GiB (lowest observed 46 GiB). External clones/targets live outside the repo under `/tmp/opencode/downstream-apps/` (sources) and `~/turso-work/.downstream{,-targets}` (venvs/targets); nothing downstream is committed except harness specs/scripts and raw logs.

Important methodology note: a shared cargo target dir corrupts downstream multi-arm builds (unhashed `libturso_sdk_kit.rlib` collides across different `turso_core` sources and produces trait-mismatch compile errors). All downstream arms therefore use **per-arm target dirs**. This cost ~1–2 GiB per arm.

## Results

### Toasty (tokio-rs/toasty @ `0e1ac9d9`) — ORM OLTP

Custom deterministic workload binary (20k users + 20k posts, tx-batched inserts, key/unique/filter/indexed queries, updates, then a raw-SQL GROUP BY/DISTINCT aggregation phase over the same tables; seed fixed). 7 repeats round-robin, release builds:

| Arm | Median wall | RSS max |
|---|---|---|
| app-pinned (turso 0.8.4) | 1.359 s | 29.2 MiB |
| upstream-pin | 1.372 s | 29.6 MiB |
| fork-integration | 1.358 s | 29.3 MiB |
| fork-integration + `TURSO_HASH_AGG=1` | **1.299 s** | 28.3 MiB |

Stdout checksums identical across all 28 runs. Read: generic ORM CRUD is at parity (fork vs upstream-pin −1.0%, inside noise); the hash-agg arm is −5.3% vs upstream-pin median on the total workload (agg phase is a minority share, so the aggregation-phase gain is larger). Toasty's generated driver integration suite: **917 passed / 0 failed on both fork and upstream arms**.

### Burn (tracel-ai/burn @ `f58056e8`) — dataset storage

`burn-dataset` SqliteDataset round-trip: write 200k items, publish (commit + WAL TRUNCATE checkpoint), random-access `get_many`. 5 repeats:

| Arm | Median wall | RSS max |
|---|---|---|
| app-pinned (turso 0.8.4) | 1.057 s | 31.7 MiB |
| upstream-pin | 1.051 s | 32.4 MiB |
| fork-integration | 1.055 s | 32.3 MiB |

Checksums identical. `cargo test -p burn-dataset --features sqlite`: **69 passed on fork arm**. Read: parity; the WAL-checkpoint publish path shows no measurable fork delta at this scale.

### Readest engine shapes (tauri-plugin-turso @ `1b974a3a`) — LIKE + FTS + checkpoint

Production SQL shapes from Readest's library search (`search_sections` folded-text LIKE prefilter) and Reedy FTS (`USING fts(text)`, `fts_match`/`fts_score`), driven through the `turso` crate exactly as the plugin wrapper calls it (the Tauri command layer itself needs a Tauri runtime and is not exercised). 30 books × 10 sections × 8k chars, deterministic. 7 repeats:

| Arm | Median wall | RSS max |
|---|---|---|
| app-pinned (turso 0.8.4) | 0.439 s | 43.4 MiB |
| upstream-pin | 0.375 s | 40.3 MiB |
| fork-integration | **0.343 s** | 40.5 MiB |

Fork is −8.5% vs upstream-pin with non-overlapping ranges (fork max 0.345 s < upstream min 0.373 s). Checksums **and on-disk DB sizes identical** across all arms (`like_db_bytes=5091328`, `fts_db_bytes=5324800`) — no format divergence. The plugin crate itself compiles and passes its test against the fork (`cargo test` in plugin-fork, 1 passed).

### Cognee (topoteretes/cognee v1.6.3 @ `0a2853d3`) — graph + vector + cache

Stage 0 (pyturso-only workload replicating Cognee's graph/vector SQL shapes; 5k×384 vectors, 200 top-15 searches verified against a NumPy oracle, graph DISTINCT/GROUP BY/neighborhood walks; 7 repeats):

| Arm | Median wall | RSS max |
|---|---|---|
| app-pinned (pyturso 0.7.2) | 3.685 s | 120.9 MiB |
| upstream-pin (wheel built from pin) | 2.123 s | 121.3 MiB |
| fork-integration (wheel built from `8643744a0c`) | 2.141 s | 115.3 MiB |

Checksums identical across all 21 runs. Read: fork ≈ upstream-pin (+0.8%, noise); the pin itself is −42% vs the app-pinned 0.7.2. Most fork slices (plan cache, TurboQuant/Matryoshka/dense-cache, batch-compute, compact JSONB) are **not reachable from Cognee's SQL path** (verified: bindings/python identical between pin and fork; `TURSO_HASH_AGG=1` is the one reachable fork lever and was not part of the primary Cognee comparison).

Stage 1 (Cognee's own no-LLM Turso adapter suite, WAL mode; wheel swapped in one venv, `--runxfail` on source arms because the 0.7.2 join bug is fixed at the pin):

| Arm | Result | Suite wall |
|---|---|---|
| app-pinned 0.7.2 | 263 passed, 1 xfailed | 10.13 s |
| upstream-pin wheel | 264 passed | 9.59 s |
| fork-integration wheel | 264 passed | 9.53 s |
| fork-integration, `TURSO_JOURNAL_MODE=mvcc` | 264 passed | 9.58 s |

## Interpretation (honest summary)

- **No correctness regressions downstream**: 917 Toasty driver tests, 69 Burn dataset tests, Cognee adapter suite (WAL+MVCC), Readest plugin test, and byte-identical checksums/DB sizes everywhere.
- **Measurable fork gains where fork slices are reachable**: Readest-shaped FTS workload −8.5% vs upstream-pin (T11 FTS top-k / WAL paths), Toasty hash-agg arm −5.3% total (−5.3% vs upstream). 
- **Parity elsewhere**: generic ORM CRUD (Toasty), dataset publish (Burn), Cognee graph/vector (fork ≈ pin; both far ahead of app-pinned 0.7.2). A null delta here means "slice not reachable / not hot on this shape", not "fork has no effect" — reachability per app is documented in the audit notes (`reports/raw/T23/` build logs and this report's arms).
- Spice.ai was **excluded after audit**: current trunk has no Turso dependency at all (Cayenne metastore is rusqlite). Probe is not dependency-only swappable (coupled to the v0.3-era `turso_core` direct API; needs a bounded migration) — round 2 candidate.

## Evidence

Raw logs in `fork-work/reports/raw/T23/` (build logs per arm, bench runner logs, suite logs, wheel-build logs). Specs: `fork-work/bench/downstream-apps/{toasty-oltp,burn-dataset,readest-workload,cognee-stage0}.json`; workload sources under `/tmp/opencode/downstream-apps/t23-{toasty,burn,readest}-workload/` (external, regenerable from the templates described here) and `cognee_stage0.py` in-tree. Wheel SHA-256: upstream `a54aaa759f…`, fork `31e315dc75…` (both report version `0.9.0rc8`; provenance is by hash + source SHA, never version string).

Commands (representative): `python3 fork-work/bench/downstream-apps/run_bench.py --spec <spec> --out <results.json> --repeats 7 --skip-builds`.
