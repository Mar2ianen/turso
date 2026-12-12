# T20 — MVCC/WAL/replication/recovery audit slice 1: report

Status: REVIEW (audit + run matrix; review APPROVE-WITH-FIXES applied in `05af44b52f` — wording/provenance only, backup log rerun with full logging).
Branch: `t20-recovery` from pinned base `0a340583ea`, pushed to fork.
This branch adds only this report, raw logs under
`fork-work/reports/raw/T20/`, and the pin `.gitignore` fork-work log exception.

## Audit surface (from pin source/docs)

- MVCC via `PRAGMA journal_mode='mvcc'` + `BEGIN CONCURRENT`;
  passive checkpoint is experimental and the concurrent-simulator
  README says swarm never enables it due to open recovery bugs,
  in tension with docs calling MVCC mode generally "production ready" (passive checkpointing itself is consistently flagged experimental) — flagged.
- COMPAT's only MVCC gap note: shared per-connection transaction can
  silently roll back a reported-success write when a sibling aborts.
- Replication is server-based (`sync/engine`, Pages vs MvccLogical
  pull protocols, synctest harness). No lag/failover/promotion API
  exists; sync server is explicitly local/dev, no auth/multi-tenancy.
- Backup is `VACUUM INTO` only; the SQLite Backup API is stub-only.
- Index methods under MVCC: FTS/backing_btree/toy-IVF declare
  transactional backing store support.

## Runs executed on pin (logs reports/raw/T20/, shared target, jobs=4)

Note: log headers record commands, seeds and timeouts; build jobs=4 and binary sha256 were not recorded in most headers (synctest-mvcc.log shows a first failed run without `--tursodb`, corrected in synctest-mvcc2.log; backup-restore.log rerun records the tursodb sha256).

| Case | Command summary | Result |
|---|---|---|
| checkpoint_crash (7 tests) | core_tester integration, --test-threads=1 | PASS 7/7 |
| checkpoint_write_failure (4 tests) | core_tester integration | PASS 4/4 |
| limbo_sim memory seed1 | single simulation, 200-interaction sequence (min clamped to max), seed 1, page_size 65536 drawn from seed, tick 10..50, simulator profile | exit 0 |
| limbo_sim mvcc_single_connection seed1 | single simulation, 200-interaction sequence, seed 1, page_size 65536 drawn from seed, default backend | exit 0 |
| synctest full suite | 84 definitions, --tursodb shared binary | 82 passed, 0 failed, 2 skipped (known @skip: mvcc-logical commit-dependency, schema rename) |
| VACUUM INTO backup/restore | WAL + MVCC dbs via CLI (VACUUM INTO commands, source counts, per-copy journal_mode and exit codes logged in backup-restore.log) | PASS both (source and reopened counts/sums match, integrity ok) |

Not run this slice (recorded as gaps, commands in audit): whopper
release matrix (seeds 1-3 MVCC + FTS modes + multiprocess kill),
limbo_sim seeds 2-3 and swarm/faultless/simple_mvcc rows, replication
lag measurement against a loopback sync server, standalone loom/nextest stress counts (nextest absent locally; synctest shuttle schedules, 200 per interleave test, did run inside the synctest suite above), kill-mid-checkpoint and real ENOSPC (no local harness exists for either).

## Local durability vs replication (kept separate)

- Local crash consistency (UnreliableIo/checkpoint tests above):
  committed-prefix contract holds on pin for the covered crash points
  (fsync-triggered). T01 branch adds an 8th checkpoint test plus
  multi-batch simulator fault cases; rerunning this matrix on T01 is
  the next slice.
- Backup RPO/RTO (local file): VACUUM INTO snapshot is consistent;
  restore = open + integrity_check (smoke above, sub-second at this
  scale). Transactions after the snapshot are absent by design.
- Replication: synctest proves loopback sync correctness only. No
  lag, partition, server-kill, or failover evidence exists; lab
  `/home/arch/turso-nedobot-lab/results/replication.csv` likewise contains zero measurements. No HA claim.

## Open before T20 VERIFIED

- Rerun matrix on t01-wal-streaming and diff (closes part of T01 gaps:
  checkpoint-under-streaming-commit, multi-batch fault injection).
- Whopper MVCC/FTS seed matrix + multiprocess kill (WAL-only).
- Investigate/decide documented gaps if prioritized: COMPAT
  shared-transaction deferred-commit rollback, passive-checkpoint
  recovery bugs, synctest @skip mvcc-logical commit dependency.
- Loopback replication lag measurement (push-ack to pull-applied)
  with honest single-server labeling; no partition/failover claims.
- Phase timers (INSERT/COMMIT/fsync/checkpoint split) if RTO numbers
  beyond test wall time are required.
