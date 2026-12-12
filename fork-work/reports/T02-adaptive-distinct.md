# T02 — Adaptive DISTINCT: report

Status: REVIEW. Independent review: APPROVE-WITH-FIXES (logic sound,
exactly-once charging verified at both sites); fixes applied and pushed
as `62c65c3fd1` (spill-requirement inclusion, saturating accounting,
rewritten-count assert, spilled-insert delta test). hashtests still 56/56.
Branch: `t02-distinct` on pinned base `0a340583ea`, pushed to fork:
`40be9b98a2` (estimator, cherry-picked code from preserved `962c9bb`
without research artifacts) + `f356fc824f` (places charging,
capacity release, test-helper fix) + `62c65c3fd1` (review fixes). Worktree `wt/t02-distinct`.

## What the audit found on the pin

- DISTINCT dispatch exists (hash via `HashDistinct`, ordered via index
  prefix); planner never chooses a covering index solely for DISTINCT.
- Memory estimate counted payload only (~4.3x underestimate at
  1M distinct keys by lab DHAT: estimator ~22.9 MiB vs ~98.3 MiB heap).
- Spill exists but `distinct_key_places` (one map entry per distinct
  hash) was never charged to the budget, and cleared partition buffers
  retained capacity — the preserved estimator candidate alone made the
  lab 1M case slower and larger (spill triggered, metadata dominated).

## Changes in this slice

1. `HashEntry::size_from_values` charges `size_of::<HashEntry>`,
   per-value-array storage and owned text/blob bytes + slack
   (saturating), instead of payload+few bytes.
2. New `distinct_key_places` entries charge `DISTINCT_KEY_PLACE_BYTES`
   (48) to `mem_used` at both insertion sites (redistribute recording,
   vacant only; spilled inserts, new hash only). Places stay resident
   after partitions spill, so they remain charged.
3. `PartitionBuffer::clear` replaces the Vec instead of retaining
   capacity.
4. Forced-place spill tests now only rewrite places of keys actually
   on disk, preserving the buffered-key invariant under new timing.

## Tests (logs reports/raw/T02/, Rust 1.88, jobs=4)

- hashtests: 56/56 PASS (incl. new estimator, capacity-release and
  places-charging tests; the OnDiskWithoutOffset forced-place test
  passes with estimator alone and with the full slice after the
  helper fix — log `test-failing-with-estimator-only.log` is the
  estimator-only pass of that single test).
- Integration distinct filters: 9 PASS across binaries.
- Differential vs sqlite3 (`scripts/diff.sh`, stdout parsed):
  DISTINCT with NULLs and 10 vs 10.0 PASS; COUNT(DISTINCT) under
  NOCASE PASS; SUM(DISTINCT) PASS.
- fmt PASS.

## Open gaps before T02 VERIFIED

- No RSS re-measurement with repaired accounting (lab t17 harness
  repointed to this branch, release, 1M/U=1M at fixed budget):
  the estimator-only candidate previously regressed there; whether
  places charging + capacity release fix the net RSS is unmeasured.
- Planner covering-index slice (`ec0b2ec44f` on t02-distinct):
  DISTINCT-purpose order target synthesized when no ORDER BY/GROUP BY
  demands ordering, so costing can prefer the covering index; verified
  by EXPLAIN (covering index chosen with index present, hash without),
  results unchanged, distinct sqltest + optimizer tests PASS.
- Radix/bitmap aggregate DISTINCT (`distinct-radix-bitmap-stuff`,
  Aug, conflicts on pin) not ported; SELECT DISTINCT spill metadata
  remains O(distinct keys) by design (now charged, not eliminated).
- Cancellation mid-spill and TempStore::Memory unlimited-budget path
  not specifically tested in this slice.

## RSS measurement (gate closure)

Release `tursodb`, 5M rows / 1000 distinct keys (`grp`, short payload), `wait4` peak RSS:

| Shape | Wall | Peak RSS |
|---|---|---|
| `SELECT DISTINCT grp ... ORDER BY grp` (covering index) | 0.154 s | 42.0 MiB |
| `SELECT count(DISTINCT grp)` (covering) | 0.152 s | 42.0 MiB |
| DISTINCT without covering index | 0.40 s | 43.6 MiB |

Covering-index distinct (planner slice) is 2.6× faster at equal RSS in this shape. Raw: `reports/raw/T02/gates-t02-t03.json`. Radix-port remains deferred.

## Cardinality cliff fixed (spilled DISTINCT duplicate scan)

Sweep at 5M rows (release): keys 1k/10k/100k/300k/1M DISTINCT = 0.42s/0.51s/0.81s/1.38s/**29s** (RSS 671 MiB). Root cause: after spill, `insert_distinct` linearly scanned the whole partition buffer for a duplicate on every insert — quadratic in buffer size (spill threshold is the 64 MiB release mem budget crossed between 300k and 1M keys). Fix (`897d1f2533` lineage on t02-distinct, merged to integration): `PartitionBuffer` maintains a hash→count index; the duplicate check short-circuits in O(1) when the hash is absent. Same 1M-key workload after fix: DISTINCT 1.77s, count(DISTINCT) 0.43s. Radix estimator port remains deferred (the cliff was not estimator-related).
