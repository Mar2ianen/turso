# T03 — Hash GROUP BY: report

Status: REVIEW (slice A only; independent review pending at writing).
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

## Remaining slices before T03 VERIFIED

- Slice B: HashTable aggregate-entry APIs (find/insert/next/load
  spilled partitions) adapted to pin spill API; `HashAggStep/Init/Next`
  opcodes + execute + builder/explain registration; spill merge
  using `merge_agg_payload`.
- Slice C: translator gating (opt-in `TURSO_HASH_AGG=1` env for the
  experiment; only Count/Sum/Total/Avg/Min/Max, non-DISTINCT,
  no FILTER/order_cursor, not sort-elided, non-agg exprs == keys),
  HAVING simple cases, EQP note; port `test_hash_agg_spill`
  (hash on/off compared in-test) and differential fuzz vs sorter.
- Benchmark: lab group workload 1M rows/1k groups hash on/off
  (>=5 reps, wall + peak RSS) vs covering-index streaming reference.

SQL cannot use hash aggregation yet (translator still sorter-based);
do not claim T03 progress beyond slice A.
