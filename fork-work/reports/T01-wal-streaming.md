# T01 — WAL streaming commit: report

Status: REVIEW. Independent review: APPROVE-WITH-FIXES (cherry-pick is
patch-id exact; mechanism sound). Review fix implemented and pushed as
`8e4272c53a`: cached pages evicted between commit scan and collection now
fall back to the reread path instead of failing the commit. Regression
test `commit_rereads_cached_page_evicted_after_scan` fails without the
fix (exact internal error) and passes with it; checkpoint_crash_atomicity
file re-run 8/8 PASS. Goal-level acceptance (measured bounded RSS, Quint,
lost-ack/checkpoint-race coverage) remains open — not VERIFIED.
Branch: `t01-wal-streaming` = commit `896134797a` on pinned fork main
`0a340583ea`, pushed to fork (`Mar2ianen/turso`). Worktree `wt/t01-wal`.
Single cherry-pick of historical `c455f9b` (parent upstream `0cda97cf`);
applies cleanly (verified in audit by dry-run and by the cherry-pick).

## Mechanism (from audit + code)

- Commit payload bounded to one batch (<= IOV_MAX=1024 pages): evicted
  pages reread only for the active batch, buffers released on batch
  I/O completion (`WaitBatchWrites`), vector dropped after success.
- Prepared frame metadata uses page identity (`Weak<Page>` + page_id),
  so finalization touches only the original Arc allocation, never a
  replacement page in cache. Stronger than the divergent
  `t16/bounded-memory-wal` cache-peek design (not used as base).
- Deferred publication preserved: sync (`WaitSync`) before
  `commit_prepared_frames` at `WalCommitDone`; WAL format/checksums
  unchanged. io_uring production code untouched by the patch.

## Tests run (raw logs: reports/raw/T01/, toolchain 1.88, jobs=4)

| Test set | Result |
|---|---|
| `weak_metadata_*` (3) | PASS |
| `large_commit_releases_each_bounded_batch...` | PASS |
| `complete_commit_frame_image_recovers_all_transaction_contents` | PASS (19.35s; Turso+SQLite recover 20k rows) |
| `arming_torn_write_crash_after_all_write_crash_resets_mode` | PASS |
| limbo_sim: failed 2nd/3rd batch, failed sync retry, savepoint rollback, multi-batch codec, encrypted reopen, spilled-page read failure (7) | PASS each |
| limbo_sim ignored `active_wal_commit_late_io_uring_cqe...` | PASS |
| turso_core ignored io_uring x2 (`--features io_uring`) | PASS |
| same io_uring tests without the feature | 0 tests run (module cfg'd out) — logs kept |

## Open gaps before T01 can be VERIFIED (honest)

- No 1M/5M/10M RSS re-measurement on this branch yet; historical lab
  numbers (earlier prototypes: 1M 213.9→100.9 MiB) are not c455 evidence.
  The goal figure "2017.6→98.3 MiB" was not found in lab delivery docs.
  Review inspection constants: payload bounded to one batch
  (~1024 x (page+24) ≈ 4.2 MiB at 4 KiB pages), but metadata retention
  is O(frames) (~56 B/page incl. Weak + PageSource, capacities retained
  for pager lifetime). Claim is therefore "bounded payload", not
  "bounded total commit memory", until measured.
- Failed-sync lost-ack semantics (crash+reopen after sync failure) untested.
- Concurrent checkpoint during in-flight multi-batch commit untested.
- Cancellation of mid-commit statement/batch beyond first-batch io_uring test.
- Metadata retention is still O(frames) (`Weak` per frame, page_sources);
  payload bytes are bounded, metadata is not.
- Quint branches (`quint-wal-model`, `verification/wal-sync-error`) stay
  research references; not cherry-picked (swamps the patch).

## Integration

Cherry-pick is one commit on the pinned base; rebase risk on future
upstream sync is in pager.rs/wal.rs commit paths. Push target fork only.

## RSS-at-scale measurement (gate closure, integration `ff8a354137` lineage binary)

Single-transaction bulk insert (`BEGIN; INSERT ... generate_series; COMMIT`, WAL mode, release `tursodb`, peak RSS via `wait4` rusage; binary sha256 `4089e5f0…`, `core/storage/` unchanged since the build base `eb9fba94fd`):

| Rows | Wall | Peak RSS | DB bytes |
|---|---|---|---|
| 1M | 0.68 s | 50.4 MiB | 47,583,232 |
| 5M | 4.63 s | 62.9 MiB | 244,240,384 |
| 10M | 9.79 s | 78.8 MiB | 493,645,824 |

Peak RSS grows ~3 MiB per additional 1M rows (50→79 MiB over a 10× data increase), consistent with bounded streaming metadata (1024-page batches) plus page-cache/allocator growth — not O(rows) frame metadata retention. Raw: `reports/raw/T01/T01-rss.{json,log}`. Remaining T01 gates: Quint/lost-ack formal verification (unchanged).

## Size attribution (1M rows, same shape as RSS run)

`page_count=11617`, `page_size=4096`, `freelist=0`, file bytes == page_count*page_size exactly (no file-level slack). `dbstat`: table `t` = 47,579,136 B over 11,616 pages (~86 rows/page). Payload text totals 34,888,896 B, so per-row cost is 47.6 B vs 34.9 B payload: ~36% overhead is per-record framing (cell pointer array, payload-length/rowid varints, record header serial types), not fragmentation (freelist 0, pages ~99% full). No storage compression exists in the engine; compression opportunity is workload-dependent.
