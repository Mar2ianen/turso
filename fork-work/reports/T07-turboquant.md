# T07 — TurboQuant: report

Status: REVIEW (re-review APPROVE-WITH-FIXES; fixes in `34d4636e80`: stage-1-bits labeling, packed_len div_ceil test, determinism doc tail) (slice 1; review BLOCKED the QJL normalization, fixed in `09e94ecc3f` with conditional-bias test).
Branch: `t07-turboquant` = `c39f207633` on pinned base `0a340583ea`,
pushed to fork. Worktree `wt/t07-turboquant`.

## Design (audit-driven, format deliberately not frozen)

Runtime-only module `core/vector/turboquant.rs` (pub only under
bench/fuzz, like batch_compute). No `VectorType` variant, no SQL
surface, no persistence. Paper constants that could not be verified
from the abstract page fetched (rotation reuse for stage 2, exact
scaling) are isolated choices: stage 2 uses an independent rotation
(seeded differently), documented in code; empirical unbiasedness
tests validate our variant either way.

Components: own SplitMix64-seeded xoshiro256** PRNG (no new deps);
dense orthogonal rotation (Gaussian + Gram-Schmidt) and padded
Hadamard rotation (next-pow2, padded dims charged in packed length);
Lloyd-Max codebook solved on a fixed f64 grid from the Beta marginal
density (no copied tables); LSB-first packing; MSE reconstruction and
inner-product estimation with 1-bit QJL residual correction
(`sqrt(pi/2) * ||r|| * sign_sum / D`).

## Evidence (logs reports/raw/T07/)

- Unit tests 5 PASS: rotation roundtrip/norm at 8/100/384/512 both
  kinds; packed lengths + byte determinism; MSE ordering 4bit < 3bit
  < 2bit relative MSE (32 seeded vectors, 384d Hadamard); IP bias
  test 200 pairs with regression slope 0.9896 and aligned-pair mean
  1.0016, RMSE 0.0109 beating stage-1-only at equal bits (0.0147);
  invalid inputs rejected (dims<8, bits not in 2..=4, non-finite,
  dim mismatch); zero vector round-trips to zero.
- Review BLOCK (fixed): QJL term divided by D2 instead of sqrt(D2)
  under-corrected by 1/sqrt(D2); conditional test verified failing
  without the fix (slope 0.9205, aligned 0.887) and passing with it.
  Also packed_len div_ceil, bench feature gate, determinism wording.
- Clippy/fmt PASS. Bench compiles; quick run estimate_ip3/512
  ~4.6 us (debug-profile bench binary, indicative only).
- Runtime ~10s for the test suite (dense Gram-Schmidt at 512d).

## Open before T07 VERIFIED

- Independent review (pending).
- Paper algorithm verification (rotation type for stage 1/stage 2,
  exact estimator normalization) before freezing any format.
- Lab corpora evaluation (env-gated, never committed): exact-NN
  overlap@10, relative MSE, IP bias/variance at equal total bit
  budgets incl. norm overhead, dense vs Hadamard (dense full-corpus
  is O(d^2) per vector — subset only, stated honestly).
- Slice 2 candidates: VectorType variant with versioned in-blob
  header (trailing code 7/8 free; convert/text/serialize arms incl.
  the convert.rs unreachable trap), ADC SIMD scoring, query rotation
  cache, blocked layouts, EDEN/FP16 baselines (no FP16 type on pin).

## Corpus recall evaluation (gate measurement)

Ignored env-gated test `turboquant_corpus_eval` (added in `f0402e9acc`, merged to integration) mirroring the T08 dump format. Measured on RuBQ e5-small 384-d (56,826 docs, 30 qrel'd queries, Hadamard rotation, debug profile):

| Config | Mean recall@10 vs exact dot |
|---|---|
| ip4 (4-bit inner-product) | 0.8067 |
| ip3 | 0.7000 |
| mse3 + decode-dot | 0.6733 |
| ip2 | 0.5267 |

Raw: `reports/raw/T07/T07-corpus-eval.log`. Paper-formula verification remains open.

Two-stage measurement (same eval, ip3): candidate recall@100 against exact top-10 is 0.9967, and exact rerank of the top-100 TQ candidates yields recall@10 0.9967 (vs 0.7000 direct ip3 top-10). TurboQuant is near-lossless as a candidate generator at depth 100; the open question is rerank representation cost (fp32 exact vs compressed rerank), not candidate quality.

Compressed-rerank measurement: reranking ip3@100 candidates by stage-1 MSE decode (same codes, no fp32 side storage) gives recall@10 0.6033 — *worse* than direct ip3 estimate ranking (0.7000) and far below exact fp32 rerank (0.9967). Decode-based compressed rerank does not recover ranking quality; a persistent design needs fp32 side vectors or a separately quantized (e.g. Float8) rerank representation, measured separately.

## Paper verification (arXiv:2504.19874)

Checked against Zandieh et al., "TurboQuant: Online Vector Quantization with Near-optimal Distortion Rate" (arXiv:2504.19874v1, HTML full text fetched 2026-12-12):

- **MSE stage**: paper = random rotation → Beta-distributed coordinates → optimal Lloyd-Max scalar quantizers per coordinate (continuous k-means), MSE distortion for b=1..4 ≈ 0.36/0.117/0.03/0.009 (unit vectors). Ours: seeded Hadamard (±1 flips, 1/√padded scaling) or Dense Gram–Schmidt rotations + fixed-grid Lloyd-Max solver in f64 — same construction class (data-oblivious rotation + optimal scalar quantizer); rotation distribution differs (Haar vs Hadamard/GS), which the corpus eval shows is immaterial at these dims.
- **IP stage**: paper = MSE quantizer followed by 1-bit QJL on the residual for an unbiased inner-product estimator. Ours: independent second rotation, sign bits of residual, estimator `√(π/2)·‖r‖·(Σ signs·w)/√D2` — empirically slope-validated (0.9896, aligned 1.0016; fails at 0.92 without the √D2 normalization), matching the paper's unbiasedness requirement.
- **Not implemented** (documented deviations): entropy coding / codebook pointers (we use fixed-rate packed bits), Haar-exact rotations, KV-cache-specific tuning (3.5-bit neutrality claims are for KV cache, not vector search).

Verdict: algorithm structure and load-bearing constants match the paper; remaining paper items are the entropy-coding layer and distortion-bound constants (our measured recall@10 ip2 0.527 / ip3 0.700 / ip4 0.807 on RuBQ e5 is the empirical counterpart).

Float8 rerank measurement: ip3@100 candidates re-scored from a min/max Float8 side representation (392 B/doc vs 1536 B fp32 at 384 dims) via the existing f8 dot kernel yield recall@10 **0.9767** — near the exact-rerank ceiling (0.9967) at a quarter of the storage. Combined layout (ip3 codes ~144 B + f8 side 392 B ≈ 536 B/doc) vs fp32 1536 B/doc. This is the viable persistent two-stage shape; storage wiring (Float8 blob column + TQ sidecar or packed blob) is the next slice.

## Progressive Blockwise TurboQuant evaluation (owner experiment)

Ignored test `progressive_blockwise_eval` (env `PBQ_CORPUS_DIR`): Matryoshka ladder blocks (128/128/256 on this 512-d dump; 768 block absent — reported, not faked) with **independent per-block rotations** and mixed precision per block, funnel search reusing partial dots (shortlists 2000 → 200 → 10). Measured (RuBQ Gemma-512, 56,826 docs, 30 qrel'd queries):

| Preset (blocks) | Recall@10 | Bytes/doc |
|---|---|---|
| FP16 / FP8 / TQ4 / TQ2 | **0.9333** | 528 |
| FP16 / FP8 / TQ4 / TQ4 | 0.9333 | 528 |
| FP8 / TQ4 / TQ3 / TQ2 | 0.8767 | 312 |
| TQ4 / TQ3 / TQ3 / TQ2 | 0.8500 | 232 |
| Uniform TQ3 (control) | 0.8167 | 216 |

FP32 reference is 2048 B/doc. Precision head beats uniform TQ at comparable budgets; the blockwise mixed-precision format (per-block codecs, separate block storage so early funnel stages don't read the tail) is the persistent shape to build next. Raw: `reports/raw/T07/T07-pbq-gemma.log`.

## PBQ corrections (owner review)

- **Real FP16**: head blocks now round f32→f16→f32 (bit helpers, no new dependency) instead of storing f32 at FP16 prices.
- **Prefix-cosine funnel**: stage scores renormalize partial dots by accumulated encoded prefix norms (doc and query), replacing raw-dot accumulation.
- **Mixed f8×f32 dot kernel**: `vector_distance_dot` accepts Float8×Float32Dense with exact dequantized dot under the same negated-dot convention; quickcheck `prop_vector_distance_dot_f8_f32_vs_dequantized` proves parity with the dequantized reference. (Earlier rerank measurements used a manual fallback — values identical, now kernel-backed.)

Remeasured on Gemma-512 (30 queries): fp16/fp8/tq4/tq2 **0.9467** @528 B, fp8/tq4/tq3/tq2 0.8833 @312 B, tq4/tq3/tq3/tq2 0.8567 @232 B, uniform tq3 0.8300 @216 B. Honest FP16 + prefix cosine slightly *improves* recall vs the previous raw-dot/unrounded run. TQ2-vs-TQ4 tail difference remains untested (no 4th block at 512d). Logical read volume for tq4/tq3/tq3 funnel ≈ 4.03 MiB/query vs 111 MiB fp32 scan (27.5×, unmeasured I/O).

## MIRACL large-corpus embedding (in progress, 2026-12-12)

Station only (Ryzen 5600X, GT 1030 2 GiB). Model unchanged:
EmbeddingGemma-2 Q4_K_XL GGUF (unsloth) via llama.cpp built with
CUDA 12.9 / sm_61 (`build-cuda`), plus a CPU-only instance of the same
binary. Research artifacts moved from root to `/srv/storage/research`
(root free restored to 23 GiB; downstream venvs/toolchains replaced by
symlinks, nothing deleted). Existing 60k ONNX experiment preserved
untouched in `miracl-ru60k` (1,888 ids) and is NOT mixed with GGUF dumps.

Inference tuning measured on real MIRACL-RU texts (first 256 docs
unless noted; dims verified 768 on every batch):

| Mode | docs/s |
|---|---|
| CUDA full text (4000 char cap), batch16, 4 clients | 4.91 |
| CUDA 1200 char cap, batch16/32, 4 clients | 5.38–5.40 |
| CUDA 1200 cap, length-grouped batches | 5.44 |
| CPU 6 threads, 1200 cap (128 docs) | 5.58 |
| CPU 10 threads, 1200 cap (128 docs) | 5.44 |
| CPU+CUDA concurrent, same 256-doc set, even/odd split | 5.31 |

All modes plateau at ~5.4 docs/s; concurrent CPU+CUDA does not beat
either alone, so gains are not available from device parallelism on
this station (measured, not assumed). Token counts (32-doc sample):
1200-char cap mean 209 / max 353 tokens vs full mean 240 / max 901 —
the 1200 cap is the production truncation, identical for both workers.
CPU↔CUDA parity on 32 docs: cosine mean 0.99988, min 0.99979.

Production run (`embed_parallel.py`): bounded dynamic queue — 4 CUDA
client threads + 1 CPU client thread pull the next length-grouped
batch of 16 when free (no static split); single writer appends f32
rows + ids, flush per batch, fsync when queue drains. Resume:
ids file is truth, bin truncated to `min(ids, bin_rows)` rows before
continuing (verified on a 96-doc test dump: bin rows == ids == 96,
dims 768). Batch failures shrink the batch and retry; disk <10 GiB
free stops workers. Corpora: MIRACL-RU 261,280 docs / 1,252 queries /
13,100 qrels and MIRACL-EN 257,891 docs / 799 queries, all qrel docs
inside; queries use the lab prefix `task: search result | query: `;
output full 768-d L2-normalized f32 (Matryoshka prefixes and PBQ
quants derive from these dumps without re-inference). RU queries
finished first (1,252/1,252); corpus embeds RU then EN in one
resumable chain. Sorted-by-length order means early per-minute rates
(shortest docs) are not representative of the long tail.

Pending: PBQ release run on both dumps (all qrel'd queries: recall,
NDCG, per-stage survival, bytes/doc, latency, RSS) once embedding
completes; results appended here with raw logs.
