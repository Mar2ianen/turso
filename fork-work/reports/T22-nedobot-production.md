# T22 — NedoBot production: slice 1a verification-only results

Status: REVIEW (slice 1a verification + slice 1c RuBQ hybrid bench done in scratch; importer rewiring/production switch NOT done and not attempted without owner permission).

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


## Slice 1c: RuBQ hybrid bench (scratch bin `rubq_hybrid`)

New scratch-only harness bin (never in lab): ingests RuBQ corpus + e5-small 384-d vectors (NPZ ids verified == CSV doc_id order, symmetric diff 0) into a scratch Turso DB with `ru_stem` FTS + `toy_vector_dense(emb) WITH (oversample = 10, prefix = 128)`, then evaluates BM25-only, dense-approx-only, and RRF-fused (k=60, branch LIMIT 100) over all 1,692 queries (macro metrics, same formulas as lab baseline):

| Arm | NDCG@10 | MRR@10 | Recall@10 | Recall@100 | Latency p50 |
|---|---|---|---|---|---|
| BM25 only | 0.3690 | 0.3701 | 0.5201 | 0.7672 | 38 ms |
| Dense approx only | **0.6560** | **0.6623** | **0.8056** | 0.9160 | 12.5 ms |
| RRF fused (equal weight) | 0.5161 | 0.5135 | 0.6930 | **0.9290** | ~0 ms (fusion itself) |

Honest negative for equal-weight RRF at the top of the ranking on this corpus: fusing weak BM25 (0.369) with strong dense (0.656) at equal weight *hurts* NDCG@10/MRR (0.516/0.513) while improving deep recall@100 (0.929, best of the three). Weighted fusion (dense-heavy) is the obvious follow-up; slice-1 RRF as documented in T12 is not a free win here. BM25 numbers reproduce the slice-1a standalone rerun exactly. Raw: `reports/raw/T22/rubq-hybrid.jsonl`, `T22-rubq-hybrid.log`.

## Evidence

- `reports/raw/T22-build3.log` (build), `T22-rubq.log` (RuBQ JSONL line), `T22-inspect-mainfull.log` (2,260,410 rows / 8 chats), `T22-inspect-copy.log`, `T22-corpus1k.log` (fresh-DB schema caveat).
- Scratch tree is deletable without affecting lab state (`~1.2G` target + DB copies under `~/.downstream/t22-slice1/`).
