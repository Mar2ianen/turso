# T22 — NedoBot production: slice 1a verification-only results

Status: REVIEW (slice 1a scratch verification done; importer rewiring and production switch NOT done and not attempted without owner permission).

Scratch: `/home/arch/turso-work/.downstream/t22-slice1/` (lab tree untouched; `rustc 1.95.0`, `CARGO_BUILD_JOBS=4`, per-scratch target dir 1.2 GiB). Integration measured: `eb9fba94fd` (harness path-dep swapped from lab `src/turso` `ca7c4b4d8` to integration `bindings/rust` in the scratch copy only). Goal `goals/T22-nedobot-production.md`. **Production switch was not performed** (goal requires owner permission) and no lab source or DB original was modified (sha256 verified before/after).

## What ran

1. **Harness build against integration**: `turso_harness` bins (`corpus_core`, `fts_core`, `rubq_turso_fts`, `inspect_corpus`) build `--release --offline` with host cargo cache on rustc 1.95.0 (integration `bindings/rust`, features `fts,simd`). The lab's own cargo-home cache lacks integration-only deps (`anodized` resolution failure recorded in `reports/raw/T22-build.log`); host cache succeeds. Integration in-tree toolchain is 1.88; the harness requires ≥1.94 via sqlx 0.9, so 1.95 was used (fork code on 1.95 already proven in T23 downstream builds).
2. **RuBQ BM25 rerun** (`rubq_turso_fts`, seed-free deterministic corpus, `ru_stem`): NDCG@10 **0.3690** vs lab baseline **0.3637** (+0.0053), recall@10 0.5201 vs 0.5112, recall@100 0.7672 vs 0.7616, MRR@10 0.3701 vs 0.3658 (`results/turso-rubq-turso-fts-s56826-seed1729.jsonl`). Small improvement, not exact parity — consistent with T11 composite Top-K rowid tie-breaking changing equal-score order. Indexing 8.2 s, 6,917 docs/s; db 77,156,352 B after vacuum (baseline 77,262,848 B). Raw: `reports/raw/T22-rubq.log` + scratch `results/rubq-turso-fts.jsonl`.
3. **Existing-DB open compatibility**: copies (never originals) of lab `db/turso-main-full/messages.db` (368 MB) and a 91 MB smoke DB open under integration Turso. Full corpus copy: `messages` 2,260,410 rows, 8 distinct chats, `messages_fts` index present (`reports/raw/T22-inspect-mainfull.log`) — matches the goal corpus shape. Originals' sha256 unchanged after runs.
4. **corpus_core smoke caveat**: `corpus_core` expects a prebuilt `messages` schema DB (fails "no such table: messages" on a fresh path, and the smoke DB family uses `bench_messages`). Smoke parity therefore ran via `inspect_corpus` on copies instead; a fresh-schema corpus_core run remains untested.

## Not done / deferred

- Importer rewiring (bulk UPSERT variant is the only dialect-portable preserved patch; COPY/UNNEST are PG-only) — slice 1b candidate, needs owner go-ahead for any production-adjacent change.
- tursopg PG-wire path for sqlx migrator (lab T15 probes predate integration; `to_regclass` catalog entry exists now but implementation unverified).
- RuBQ hybrid bench (T12 deferral): NPZ↔CSV id alignment independently verified (56,826 ids, symmetric difference 0, both dumps); bench itself not run in slice 1a.
- `/userstats` bottleneck reproduction on Turso, shadow-read differential, rollback drill, replication/isolation measurements.

## Evidence

- `reports/raw/T22-build3.log` (build), `T22-rubq.log` (RuBQ JSONL line), `T22-inspect-mainfull.log` (2,260,410 rows / 8 chats), `T22-inspect-copy.log`, `T22-corpus1k.log` (fresh-DB schema caveat).
- Scratch tree is deletable without affecting lab state (`~1.2G` target + DB copies under `~/.downstream/t22-slice1/`).
