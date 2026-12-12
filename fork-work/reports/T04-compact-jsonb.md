# T04 — Compact JSONB: report

Status: REVIEW (slices 0+1; read-path wiring blocked pending design).
Branch: `t04-jsonb` on pinned base `0a340583ea`, pushed to fork:
`339166486b` (slice 0 prototype preservation),
`95656b18ed` (slice 1 compact encoder port),
`ece7e336a9` (review fixes: NULL payload reject, fallback classes).
Worktree `wt/t04-jsonb`.

## Audit conclusions

- Historical commit `396a93d` contains zero engine code: standalone
  serde prototypes + snapshots + reports/results under
  `research/indexed-jsonb/`. Nothing cherry-picks into core.
- Pin already has borrowed in-place search (`find_path_element`),
  path cache and document cache; search is linear scan with
  per-comparison escape allocations. Missing vs goal: indexed
  directory lookup and a typed borrowed JSON ValueRef.
- The goal's "2525->611 ns" figure traces to a single-process
  prototype microbenchmark (2.53us -> 0.61us) whose raw JSONL is
  absent from the preserved commit; treat as unverified.

## Slice 1 (this branch)

`core/json/compact.rs`: runtime-only JX2C v2 encoder built from
validated pin JSONB bytes (never persisted, never accepted from SQL
boundaries yet). Object keys dedup first-wins and sort by raw bytes;
lookup is allocation-free borrowed search. Unsupported inputs fail
closed to caller fallback: escaped strings/keys (TEXT5/TEXTJ escapes),
non-UTF-8 text, depth >128, INT5 hex / FLOAT5 shorthand / leading-zero
numbers, non-empty NULL/FALSE/TRUE payloads, malformed elements.
Not wired into `read_path_element`; no SQL-visible behaviour change.

## Evidence (logs reports/raw/T04/)

- Prototype standalone tests 24/24 PASS (offline, workspace-excluded).
- Compact unit tests 8 PASS (nested unicode borrowed lookup,
  first-wins duplicates, escaped/depth/corrupt fallbacks, empty and
  prefix keys, 128/129 depth boundary, mutated-bytes no-panic sweep).
- JSON unit tests 211 PASS; clippy `--features json -D warnings` PASS;
  fmt PASS.
- Review slice0+1: APPROVE-WITH-FIXES as staged unwired code;
  BLOCK for read-path wiring until translation contract and
  materialization design land (fixes applied in `ece7e336a9`).

## Open before T04 VERIFIED

- Read-path wiring design: pin-span materialization (compact has no
  mapping back to original pin element bytes), quoted-key unescape
  or fallback, negative/append locators, malformed-step fallback,
  NULL-path preservation, encode-Err => pin fallback everywhere.
- Differential property test vs `find_path_element` over generated
  and mutated documents; allocation counts; searched-lookup bench
  on pin hardware (size, first/repeated lookup, encode cost) —
  no core performance claim yet.
- Numeric fidelity decisions (INT5/FLOAT5 support vs permanent
  fallback), PG JSONB semantics explicitly out of scope.
- Fuzz target for the compact validator/encoder before any
  external-bytes acceptance.
