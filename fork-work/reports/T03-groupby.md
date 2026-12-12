# T03 — Hash GROUP BY: report

Status: REVIEW (slices A+B1+B2+C). Slice A review BLOCKED the first
merge version (src NaN loss, overflow-flag resurrection); fixes
landed as `610db46fd1` with regression tests verified to fail without
the fix. Slice B1 HashTable agg APIs `afd60e23a0`. Slice B2 opcodes
`9c44487da9` reviewed APPROVE-WITH-FIXES (F1 widths, F2 emit state —
both fixed in slice C). Slice C translator `eddc5cd69d` +
gate narrowing (see below). Slice C review: APPROVE-WITH-FIXES
(F1 emit width validation, F3 DISTINCT gate, F4 GroupedOutput/
SubqueryResult gate) — all fixed in `5f641c102a` with regression
cases in the spill test (still PASS; sqltest default unchanged
12 tie-order fails).
Branch: `t03-hash-agg` on pinned base `0a340583ea`, pushed to fork.
Worktree `wt/t03-groupby`.

Audit conclusion: neither historical branch (`group-by-hash-aggregation`
da9b845, `-split` 038c200, Jan 2026) cherry-picks onto the pin
(15-16 conflicts, deleted files, payload/gate semantics changed).
T03 is a reimplementation following the cleaner split-branch design
on top of the pin's existing payload helpers.

## Slice A (done, `1f24110674`)

`merge_agg_payload` in `core/vdbe/execute.rs` for Count/Count0,
Avg (5-slot), Sum/Total (7-slot), Min/Max, adapted from the Jan
design to pinned layouts and semantics:

- KBN compensation carried across merge; integer overflow promotes
  to float and is reported at finalize (not at merge), matching
  sequential `update_agg_payload`.
- Float merge input clears overflow flag; NaN (NULL+approx)
  accumulator is sticky; infinity counts merged for Avg/Sum/Total.
- Min/Max merge reuses `step_min_max`.
- GroupConcat/StringAgg/ArrayAgg/Mode/Percentile/JSON/External
  payloads are refused with an error (hash-agg gate will exclude them).

Tests (logs reports/raw/T03/): merged-vs-sequential finalize oracle
for Count/Sum/Total/Avg/Min/Max PASS; Sum overflow across merge
errors at finalize same as sequential; GroupConcat merge refused;
existing init (4) / finalize (4) / update (7) payload tests PASS;
clippy `-p turso_core -- -D warnings` PASS; fmt PASS.
`#[allow(dead_code)]` marks merge as staged until slice B wires it.

## Slice B1 (done, `afd60e23a0`)

HashTable agg APIs adapted to the pin spill API:
`find_entry_mut` (searches buckets, or the resident partition buffer
when spilled — entries already on disk are re-inserted and merged at
emit), `insert_group_entry` (spill transition via
`choose_partition_count`/`redistribute_to_partitions`, yields drop the
entry for caller recreation), `reset_agg_iter`, `next_agg_entry`
(Probing state after `finalize_build`; loads partitions on demand;
duplicate keys across spill chunks yielded separately for emit merge).
Tests: in-memory find/update/iterate and spilled iteration with a
duplicate key (55 hashtests PASS on this base, merge 6 PASS, clippy
`-D warnings` PASS, fmt PASS).

## Slice B2 (done, `9c44487da9`)

`HashAggStep/Init/Next` opcodes + execute ops + builder/explain/mod
wiring; emit merges duplicate keys across spill chunks with
`merge_agg_payload` (dead-code allow removed). Review
APPROVE-WITH-FIXES: F1 derive/validate payload widths in execute,
F2 per-table emit state (both fixed in slice C).

## Slice C (done, `eddc5cd69d` + gate narrowing)

Translator gating behind `TURSO_HASH_AGG=1` (prepare-time env):
not sort-elided, non-empty remaining ORDER BY (hash emit order is
arbitrary; the ORDER BY sorter above provides determinism — this
also excludes ORDER BY eliminated in favour of GROUP BY sorter
order and no-ORDER-BY queries), bidirectional non-agg == keys,
only Count/Count0/Sum/Total/Avg/Min/Max non-DISTINCT without
FILTER/order_cursor/fraction/ordered args, no grouped-output
subquery columns, no subqueries in HAVING. Main-loop HashAggStep
emission, hash emit phase (Init -> Next loop -> key copies ->
HAVING -> result/sorter insert -> HashClose), Gosub-clear skip.
Ported `test_hash_agg_spill` (500 groups spill, INT/TEXT/composite
keys, NULLs; DISTINCT section dropped — gate excludes it) PASS.

Evidence (logs reports/raw/T03/): spill test PASS; EXPLAIN shows
HashAggStep/Init/Next only with env=1; groupby sqltests hash-on:
default 50 pass / 12 fail — all 12 are tie-order permutations
(same rows, different order within ORDER BY ties: hash emit order
vs sorter group-key order; documented deviation, default-off path
unaffected), other 6 files all pass; hash-off all pass.
Benchmark (debug binary, rustc 1.95 harness, lab t17 harness copy
repointed to this branch, 1M rows / 1000 groups, 3 alternating reps
per mode in fresh processes): sorter ~3.00s / ~125 MiB maxrss,
hash ~1.94s / ~53 MiB maxrss (EQP confirms path switch). Debug
profile only; release numbers not measured.

## Remaining before T03 VERIFIED

- Tie-order fix (extend ORDER BY sorter key with group keys) or an
  explicit decision to accept hash-order ties under the opt-in.
- Cross-partition Sum overflow cancellation deviation (documented
  on merge_agg_payload) — needs exact wider total or gating.
- Differential fuzz hash-on vs sorter (port groupby_comprehensive),
  release-profile benchmark, skew/single-hot-partition behaviour,
  cancellation mid-step coverage.
- DISTINCT aggregates on hash path (currently sorter fallback).

## Release measurement (gate closure for the release-bench item)

Release `tursodb`, 1M rows / 1000 groups, `GROUP BY grp ORDER BY sum(v) DESC`, 3 reps median (wait4 rusage):

| Path | Wall | Peak RSS |
|---|---|---|
| Sorter (env off) | 0.249 s | 92–98 MiB |
| Hash agg (`TURSO_HASH_AGG=1`) | 0.139 s | 44 MiB |

Hash aggregation is 1.8× faster and ~2.1× lower peak RSS in release (debug numbers in the original report pointed the same way). Raw: `reports/raw/T03/gates-t02-t03.json`. Tie-order deviation and fuzz gates remain open as recorded.

Release-profile test run: `cargo +1.88 test --release -p core_tester --test integration_tests hash` — 9/9 PASS (`reports/raw/T03/T03-test-release2.log`, in `reports/raw/` as `T03-test-release2.log` via the T03 raw dir copy). Tie-order deviation and fuzz remain open as recorded above.

## Tie-order gate closed

Hash emit previously iterated the hash table in arbitrary order, so `ORDER BY <agg>` ties differed from the sorter path (which emits groups in GROUP BY sorter order; the final sorter is stable). Fix (`d18a3c0c15` + clippy follow-up `ac6d1c8266`, merged to integration `1a9c59c539`):

- `HashAggNextData` carries per-key sort orders taken verbatim from the planner's `group_by.sort_order`/`nulls_order` (recomputing at emit time misclassifies rewritten ORDER BY expressions — this was the root cause of the remaining `having` failures).
- Non-spilled emit collects all entries and sorts by group keys before emitting; spilled emit collects partitions globally under a 64 MiB approximate-entry cap with per-partition fallback beyond the cap (documented limitation for very large group counts).
- Regression test `test_hash_agg_tie_order_matches_sorter` (ASC+DESC) fails without the sort (hash order 4,3,1,2,10,...) and passes with it; verified in integration too.
- Full sqltest suite with `TURSO_HASH_AGG=1`: the 4 named tie tests (`group_by_complex_order_by_2`, `group_by_multiple_aggregates`, `having`, `having_with_scalar_fn_over_aggregate`) now pass; remaining 19 failures are pre-existing bytecode snapshot drift in `snapshot_tests/*` (present with hash off as well; hash-on additionally changes aggregation snapshot shapes, expected since hash opcodes replace sorter opcodes).

Follow-up fix: on cap-exceeded abandonment during global collect, previously collected partitions are still emitted (globally sorted) before per-partition fallback — an earlier draft dropped them. Independent review of the tie fix was interrupted by provider free-tier limits; self-review caught and fixed the abandonment loss with existing tests green (10/10 hash suite). A fresh independent re-review remains desirable when quota allows.
