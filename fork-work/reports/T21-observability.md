# T21 — Observability workload: report

Status: REVIEW (slice 1 suite + baseline runs; review APPROVE-WITH-FIXES applied in rerun `55cb835958`).
Branch: `t21-observability` (suite commits on pinned base
`0a340583ea`), pushed to fork. Worktree `wt/t21-observability`.
Suite code lives at `fork-work/bench/t21/` on that branch; raw JSONL
in `fork-work/reports/raw/T21/` there and mirrored here.

## Audit conclusions

- Lab harness (podman, old base ca7c4b4d, rust 1.95) is not reusable
  as-is; no log/event workload existed (no retention, high-cardinality
  GROUP BY, JSON index, concurrent ingest+search at scale).
- Historical targets 32 MiB idle / 10k events/s have no measurement
  provenance anywhere in lab or turso-work docs (goal file itself
  says do not treat as measured).
- Pin: FTS requires experimental index method; no ru_stem at pin;
  expression indexes exist; GROUP BY is sorter-only at pin (T03
  hash-agg is a separate REVIEW branch); retention via DELETE +
  VACUUM INTO (in-place vacuum partial, incremental_vacuum absent).
- Comparators present locally: SQLite 3.55.0 (FTS5), rustc 1.88/1.95;
  Quickwit/VictoriaLogs/Elasticsearch absent (deferred, recorded).

## Suite (slice 1)

Seeded generator (50 services, 200 hosts, 5000 users, weighted levels,
rare token `quixotic`, JSON attrs) and runner for variant schemas
A (plain+(ts)), B (+(level,ts)), C (+FTS), D (+JSON expression index).
Engines: Turso CLI subprocess (debug build from shared target) and
SQLite python module. Ingest wall time, sampled child VmHWM peak
(Turso only), DB bytes, queries Q1-Q5 with EQP, JSONL output in lab
contract shape. Retention (Q6) not yet implemented in runner.

## Results (raw JSONL on t21 branch; logs reports/raw/T21/)

Smoke 10k, all variants (events/s debug): Turso A 1649 / B 1367 /
C 1287 / D 1147. Main 100k, variants A/C, 3 query reps, post-fix rerun
(counts verified 100000 both engines; per-query row counts identical
across engines: Q1 100, Q2 100, Q3 50, Q4 10, Q5 1):
- Turso A: 1661 rows/s ingest, 16,166,912 B, peak VmHWM 100,804 KiB.
- Turso C: 1233 rows/s, 22,544,384 B, peak 137,092 KiB. Q2 FTS 100 ms.
- SQLite A: 831,664 rows/s (release C library — not comparable
  directly to Turso debug CLI), 16,166,912 B (identical page count).
- SQLite C: 290,461 rows/s, 21,401,600 B. Q2 10,686 ms at 100k vs
  244 ms at 10k — superlinear anomaly reproduced; the SQLite Q2 shape
  (MATCH + IN-subquery + ORDER BY rank) is not like-for-like with the
  Turso shape (fts_match + ts range + fts_score), recorded in output.
- Q3 GROUP BY service: Turso debug ~1103-1136 ms vs SQLite ~63 ms;
  Q4 high-card user GROUP BY: ~317 ms vs ~24 ms (debug vs release).
  Turso Q1 values are flagged below startup uncertainty in the JSONL
  (calibrated startup 50.2 ms).
- Review fixes applied: COUNT(*) verification with valid=false records,
  calibrated startup subtraction, provenance fields (argv, hashes,
  binary sha256, versions, pragmas, WAL bytes, timestamp), B->C FTS
  attribution (idx_level_ts is variant B; FTS delta is B->C).

All cross-engine numbers carry the debug-vs-release caveat; they are
baseline quantification, not performance claims.

## Open before T21 VERIFIED

- Independent review; release-profile Turso runs for comparability.
- Retention Q6 (DELETE + VACUUM INTO timing/size), concurrent
  ingest+search variant, idle/open-RSS metric definition for the
  embedded library (no daemon idle exists).
- Investigate SQLite Q2 superlinear anomaly before using it as oracle.
- Phase 2: Tantivy standalone lane (FTS attribution only), T03
  hash-agg and T04 compact as comparators once those branches land,
  external systems (Quickwit/VictoriaLogs/ES) as a separate task.
- Bottlenecks found become separate tasks (sorter GROUP BY cost,
  FTS ingest cost C-A, retention vacuum cost) per acceptance criteria.

## Release-profile rerun (seed 1729, 100k, variants A/C/D)

The slice-1 numbers above were debug-profile (flagged caveat). Release
binary (integration `ff8a354137` lineage, built for T16 baseline,
sha256 `4089e5f0…`), same harness/seed:

| Variant | Ingest | Rows/s | Peak RSS |
|---|---|---|---|
| A | 2.26 s | 44,292 | 54 MiB |
| C (FTS) | 2.81 s | 35,586 | 80 MiB |
| D (JSON expr index) | 2.51 s | 39,898 | 54 MiB |

Release ingest is ~25× the debug numbers (35–44k vs ~1.2–1.7k rows/s);
Q3/Q4 query medians are startup-quantized by the CLI-amortized method
and not comparable at this scale. Raw: `reports/raw/T21/T21-release-seed1729.jsonl`.
