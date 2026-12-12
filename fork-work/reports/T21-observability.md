# T21 — Observability workload: report

Status: REVIEW (slice 1 suite + baseline runs; no independent review yet).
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
C 1287 / D 1147. Main 100k, variants A/C, 3 query reps:
- Turso A: 1656 rows/s ingest, 16,166,912 B, peak VmHWM 95,264 KiB.
- Turso C: 1220 rows/s, 22,544,384 B, peak 131,736 KiB. Q2 FTS 117 ms.
- SQLite A: 855,213 rows/s (release C library — not comparable
  directly to Turso debug CLI), 16,166,912 B (identical size).
- SQLite C: 292,351 rows/s, 21,401,600 B. Q2 10,267 ms at 100k vs
  244 ms at 10k — superlinear anomaly flagged for investigation
  (external-content FTS5 + IN-subquery + ORDER BY rank shape).
- Q3 GROUP BY service: Turso debug ~1102 ms vs SQLite ~65 ms;
  Q4 high-card user GROUP BY: ~317 ms vs ~24 ms (debug vs release).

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
