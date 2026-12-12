# T05 — Memory/cache audit: report

Status: REVIEW (slice A done; review APPROVE-WITH-FIXES applied: mvcc fail-fast moved to main top, doc notes, warnings silenced).
Branch: `t05-memory` = `e078a747c8` on pinned base `0a340583ea`,
pushed to fork. Worktree `wt/t05-memory`.

## Root cause (audit)

`cargo check --workspace` failed only in `memory-benchmark` bins:
DHAT `#[global_allocator]` (3 bins) conflicts with turso's mimalloc
allocator when feature unification links `turso` with its default
`mimalloc` feature into the same binaries. `perf/fts` also enables
`memory-benchmark/fts`, so gating DHAT behind the `fts` feature would
reintroduce the conflict under workspace builds.

## Slice A changes

- Opt-in `dhat-alloc` feature in `perf/memory` (no implicit
  implication from `fts`); allocator/profiler/stats gated in the three
  DHAT bins with fail-fast messages; `fts-memory` bin now requires
  `fts + dhat-alloc`; CI test command updated to
  `--features fts,dhat-alloc`; skill/README commands updated.
- Limitation (documented in commit): `--workspace --all-features`
  still conflicts (DHAT on + mimalloc on); CI already excludes this
  package there.

## Evidence (logs reports/raw/T05/)

- `cargo check --workspace --locked` PASS (previously failed only on
  this package; see T00 report).
- `cargo test -p memory-benchmark --features fts,dhat-alloc` PASS
  (21 tests incl. DHAT assertion test).
- Fail-fast verified: bins without the feature exit 2 with guidance.
- First pin measurement (debug, rustc 1.88, shared target):
  `mvcc-row-memory --statement insert --rows 100000 --payload-bytes 100
  --mode mvcc`: committed 256.3 B/row, peak at commit 423.9 B/row,
  6.00 allocs/row; top live sites Arc<[T]> payload blobs 11.44 MB and
  MvStore table-entry closure 7.63 MB at exit (100k rows).
- Clippy: package with default features + dhat-alloc PASS;
  `--all-features -D warnings` still fails on a pre-existing
  turso_core dead-code warning unrelated to this change.

## Open before T05 VERIFIED

- Independent review of slice A.
- Release-profile second measurement (memory-benchmark main bin,
  wal/insert-heavy) and DHAT gb/tb analysis vs lab t16/t17 numbers
  (lab bases were pre-pin, rustc 1.95 — not comparable directly).
- Slice B candidates ranked in audit: close T02 RSS gate by rerunning
  the 1M-distinct workload pin vs t02-distinct; sorter arena sizing;
  Value layout split (32B/lab-derived, needs pin size_of harness);
  page-cache budget in bytes design study.
- Explicit non-goals owned elsewhere: WAL retention (T01), hash
  GROUP BY (T03), DISTINCT estimator (T02).
