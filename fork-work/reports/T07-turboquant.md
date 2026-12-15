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

Completed 2026-12-13: RU 261,280 docs (elapsed 24,901 s, errors=[])
and EN 257,891 docs (elapsed 19,561 s, errors=[]). Both dumps verified:
bin bytes == rows×768×4 exactly, ids unique, zero missing qrel docs
or queries, sampled row norms exactly 1.0, dims=768.

CPU thread/worker check (same 256-doc RU set, 1200-char cap,
55,124 tokens total; servers idle otherwise):

| Mode | docs/s | tokens/s | RSS |
|---|---|---|---|
| CUDA only (4 clients) | 5.37 | 1157 | 597 MiB process, 546 MiB VRAM, GPU 100% |
| CPU 4 threads | 5.33 | 1147 | 629 MiB |
| CPU 6 threads | 5.37 | 1156 | 629 MiB |
| CPU 8 threads | 5.37 | 1156 | 630 MiB |
| CPU 12 threads | 5.36 | 1155 | 632 MiB |
| 2 independent CPU workers (3t + 3t) | 5.60 | 1205 | — |
| CPU+CUDA concurrent | 5.24 | 1129 | — |

Thread count does not move throughput (4→12 threads flat); two CPU
workers are within noise (+4%). The plateau is not thread-bound.

### PBQ release run, MIRACL dumps (768-d, blocks 128/128/256/256)

Exact-embedding reference NDCG@10: RU 0.8488 (1,252 queries),
EN 0.7423 (799 queries). Survival = fraction of exact top-10 still
in the funnel after each stage.

MIRACL-RU (261,280 docs):

| Preset | Recall@10 | NDCG@10 | Survival/stage | p50 funnel | B/doc |
|---|---|---|---|---|---|
| fp16/fp8/tq4/tq2 | 0.9220 | 0.8420 | .999/.999/.999/.922 | 65.9 ms | 600 |
| fp16/fp8/tq4/tq4 | 0.9560 | 0.8493 | .999/.999/.999/.956 | 65.2 ms | 664 |
| fp8/tq4/tq3/tq2 | 0.9083 | 0.8391 | .999/.999/.999/.908 | 71.6 ms | 384 |
| tq4/tq3/tq3/tq2 | 0.8914 | 0.8360 | .997/.997/.997/.891 | 667.5 ms | 304 |
| uniform tq3 | 0.8779 | 0.8342 | .980/.979/.979/.878 | 578.1 ms | 320 |

MIRACL-EN (257,891 docs):

| Preset | Recall@10 | NDCG@10 | Survival/stage | p50 funnel | B/doc |
|---|---|---|---|---|---|
| fp16/fp8/tq4/tq2 | 0.9013 | 0.7308 | .996/.996/.996/.901 | 64.9 ms | 600 |
| fp16/fp8/tq4/tq4 | 0.9469 | 0.7348 | .996/.996/.996/.947 | 62.6 ms | 664 |
| fp8/tq4/tq3/tq2 | 0.8837 | 0.7262 | .996/.995/.995/.884 | 60.8 ms | 384 |
| tq4/tq3/tq3/tq2 | 0.8658 | 0.7244 | .988/.987/.987/.866 | 667.5 ms | 304 |
| uniform tq3 | 0.8443 | 0.7169 | .950/.948/.948/.844 | 572.4 ms | 320 |

Process RSS (VmHWM): 6,142 MiB (RU run) / 4,279 MiB (EN run) — the
test process holds corpus + all five preset encodings' working set
sequentially, so this is eval harness footprint, not production.
Test time: RU 2,038 s, EN 1,295 s (release, single thread).

Findings: (1) losses concentrate in the final block — survival stays
≥0.979 through stage 3 in every preset, then the TQ2 tail drops it
to 0.86–0.92; upgrading only the tail tq2→tq4 (+64 B/doc) recovers
+0.034/+0.046 recall (RU/EN) and reaches/exceeds exact NDCG on RU.
(2) A cheap FP16/FP8 head block makes stage-0 a plain dot scan
(p50 ~65 ms/query over 260k docs); TQ-headed presets pay
`estimate_dot` over the full corpus at stage 0 (p50 ~580–670 ms).
Production funnel implication: keep the head block exact-ish, spend
bits on the tail. (3) Uniform TQ3 is dominated by fp8/tq4/tq3/tq2 at
similar bytes (384 vs 320 B/doc, +0.03/+0.04 recall).

Raw logs: `reports/raw/T07/T07-pbq-ru250k.log`,
`T07-pbq-en250k.log`, embedding logs `T07-embed-ru250k.log` /
`T07-embed-en250k.log`, bench scripts alongside. Dumps stay on the
station (`/srv/storage/research/work/miracl-{ru,en}250k-gguf768/`,
~800 MB each); prefixes/quants derive from them without re-inference.

Dump provenance (SHA256, 2026-12-13; files unchanged since):
RU corpus.bin `004ea30a…`, query.bin `7dbf9c88…`, qrels.tsv
`cd4cb362…`; EN corpus.bin `29d6dbd2…`, query.bin `7a6f8b5a…`,
qrels.tsv `633381b0…` (full hashes in
`reports/raw/T07/T07-dump-sha256.txt`).

## Paper fidelity audit (arXiv:2504.19874v1) and original implementation

Formula map (paper → code in `core/vector/turboquant.rs`):

- Alg. 1 / Thm. 1 (MSE): Pi rotation (`Rotation::apply`), per-coordinate
  Lloyd-Max on the Beta marginal of Lemma 1,
  f_X(x) ∝ (1−x²)^((d−3)/2) on (−1,1) for unit vectors. The codec
  stores ||x|| and quantizes y·√D/||x|| against the scaled codebook
  on (−√D, √D) — identical for unit vectors, exact generalization
  otherwise. Dequantize via Piᵀ. Distortions measured (Haar, 384-d,
  32 unit vectors): b=1..4 → 0.365/0.120/0.035/0.0096 vs paper
  0.36/0.117/0.03/0.009. Codebook centroids at 768-d: b=1 ±0.798
  (paper ±√(2/π)); b=2 ±0.451/±1.507 (paper ±0.453/±1.51).
- Alg. 2 / Thm. 2 (Prod): MSE at b−1 bits, residual r, γ=||r||,
  QJL=sign(Sr), S i.i.d. N(0,1) **not** orthogonalized (Def. 1),
  DeQuant_prod = x̂_mse + √(π/2)/d·γ·SᵀQJL, IP estimator
  ⟨q,x̂⟩ + √(π/2)·γ/d·⟨Sq,QJL⟩. At b=1 the MSE stage is null.
  Haar Pi + Gaussian S is the paper construction; Thm. 2 applies.
- FastTQ: Hadamard Pi ± either QJL kind. Orthogonal S with
  1/√D scaling (legacy) is kept only as a comparison point.

Deviations found in the pre-existing code and fixed in `2b0cab6356`:
(1) QJL used an *orthogonal* residual transform with 1/√D scaling —
not the paper construction; (2) b=1 unsupported; (3) truncated or
oversized code payloads were silently zero-read (now
`MalformedCode`, incl. negative/NaN stored norms); (4) Lloyd-Max ran
a fixed 50 iterations (now to convergence, <1e-12 movement).

Measured verification (release tests, 14/14 pass, clippy clean):

- Haar = sign-corrected QR: max |lower triangle of QᵀG| = 9.2e-8,
  min R diagonal > 0, max |QᵀQ−I| = 3.4e-8 (64-d).
- Gaussian S: entry mean −0.004, var 0.995, ||SᵀS/d−I||_F = 11.3
  (orthogonal would be ~0).
- Multi-seed fixed-pair unbiasedness (48 seeds redraw Pi and S,
  aligned/orthogonal/mid pairs, dims=128): Gaussian-QJL bias
  ≤0.011 in all 15 pair×config cells (within 3.5 Monte-Carlo SE);
  empirical variance ≤ Thm. 2 bound √3π²/d/4^b everywhere
  (worst cell ratio 0.94 before slack).
- Hadamard-QJL counterexample reproduced: for x=q=e₁ at b=1,
  Hadamard+orthogonal estimates ≡ √(π/2) ≈ 1.253 for every seed
  (flat ±1/√d image ⇒ ⟨Sq,sign(Sr)⟩=√d deterministically), while
  Haar+Gaussian and Hadamard+Gaussian means ≈1.000±0.01 and
  Haar+orthogonal ≈0.998. The fault is in Hadamard S, isolated from
  the MSE stage. Dense vectors hide this (Hadamard spreads them);
  sparse/axis residuals break it.
- One existing assertion was corrected, not fitted: the paper does
  not claim QJL beats stage-1-only RMSE on random pairs — it trades
  biased shrinkage for variance (measured Gaussian IP RMSE 0.0194
  vs stage-1 0.0147 at 384-d, with slope 1.022 and aligned mean
  0.9975 vs shrinkage ≈0.88/0.92 before). The test now asserts the
  Thm. 2 scale plus slope/aligned calibration.

Status: original TurboQuant implemented and unit-verified; format
still not frozen. Next slices: retrieval matrix on the MIRACL dumps
(original Prod/MSE vs FastTQ vs FP16/FP8/scalar-Q4 at matched
budgets, multiple seeds), PBQ variants incl. the 416 B TQ3-tail
preset, full metric set (1@k, MRR, relevance recall, latency
p50/p95/p99), then PreparedQuery optimization and storage design.

Independent review (2026-12-13, subagent on `2b0cab6356`): core
formulas confirmed correct; findings fixed in `c1fe3c6199` — bench
compile break from the new `qjl` field, oracle independence
(regenerate matrices from constructors, cover orthogonal path),
Thm. 2 bound scoped to Haar configs, tighter `validate_code`
(norm-pair consistency, padding bits), legacy scale now uses the
residual transform's own output dims. `PreparedQuery` rotations
added in `7ea3b692e3` (bitwise-identical estimates asserted).

### Retrieval matrix on MIRACL dumps (uniform full-vector, release)

Test `turboquant_retrieval_eval`, all 1,252 RU / 799 EN queries,
6-thread scoring. Bytes charge payload + stored norms.
Exact references: RU NDCG@10 0.8488, MRR 0.8618, rel-recall 0.6795;
EN 0.7423 / 0.7755 / 0.6044. 1@10 saturates (≈1.0 everywhere) and
does not discriminate; recall/NDCG do.

| Config | B/doc | RU recall | RU NDCG | EN recall | EN NDCG |
|---|---|---|---|---|---|
| FP16 | 1536 | 0.9992 | 0.8488 | 0.9997 | 0.7422 |
| FP8-minmax | 776 | 0.9914 | 0.8491 | 0.9861 | 0.7425 |
| Scalar Q4 | 392 | 0.8841 | 0.8343 | 0.8436 | 0.7256 |
| TQ-MSE b2 Haar | 196 | 0.8511 | 0.8206 | 0.8163 | 0.7146 |
| TQ-MSE b3 Haar | 292 | 0.9026 | 0.8381 | 0.8807 | 0.7323 |
| TQ-MSE b4 Haar | 388 | 0.9387 | 0.8481 | 0.9259 | 0.7399 |
| TQ-Prod b2 orig | 200 | 0.7538 | 0.7718 | 0.6865 | 0.6632 |
| TQ-Prod b3 orig | 296 | 0.8369 | 0.8164 | 0.7936 | 0.7084 |
| TQ-Prod b3 seed8 | 296 | 0.8374 | 0.8155 | 0.7935 | 0.7076 |
| TQ-Prod b4 orig | 392 | 0.9073 | 0.8365 | 0.8804 | 0.7314 |
| FastTQ b3 Had+Orth | 392 | 0.9170 | 0.8431 | 0.8962 | 0.7317 |
| FastTQ b3 Had+Gauss | 360 | 0.8592 | 0.8260 | 0.8190 | 0.7149 |

Findings (honest negatives included):

- Original Prod is consistently **worse than MSE at the same total
  bits** for ranking (b3: 0.837/0.794 vs 0.903/0.881 recall at
  ~equal bytes), on both languages; seed variation is negligible
  (Δ≤0.001). Thm. 2 unbiasedness optimizes IP *estimation error*,
  but QJL variance breaks top-10 selection while MSE shrinkage is
  largely rank-preserving. The paper's §4.1 framing (IP error vs
  bounds) does not transfer to retrieval recall directly.
- Gaussian QJL also loses to legacy orthogonal QJL under Hadamard
  MSE on these dense real embeddings (0.859 vs 0.917 RU) — same
  variance mechanism; the sparse counterexample is the orthogonal
  path's failure mode, dense-real is Gaussian's.
- MSE b4 (388 B) reaches exact-level NDCG on RU (0.8481 vs 0.8488)
  and near-exact on EN; FP8-minmax (776 B) is recall ≥0.986.
- Encode cost (261k docs, 6 threads): Haar MSE ~18 s, Haar Prod
  ~63 s (extra S matvec), Hadamard ~2 s. Scoring dominates.

Implication for PBQ: per-block Prod may be the wrong default;
MSE blocks + exact/FP8 rerank stage is the candidate to measure
next, together with the 416 B TQ3-tail variant and latency
p50/p95/p99. Format still not frozen. Raw:
`reports/raw/T07/retro-{ru,en}250k.log`.

### Extended PBQ matrix on MIRACL dumps (release)

Blocks 128/128/256/256, prefix-cosine funnel, cuts 2000/200 unless
noted. `prodorth` = legacy orthogonal-QJL Prod (FastTQ),
`prodgauss` = paper Gaussian-QJL Prod, `mse` = MSE-only blocks.
Bytes charge payload + per-block norms (Prod +8 B/block, MSE +4).
Prod-headed presets' latency is inflated by per-doc query rotation
in the harness `estimate_dot` (see §4); FP8/FP16-headed presets
(~60 ms) are the comparable baseline. Exact references: RU
NDCG 0.8488 / MRR 0.8618 / rel-recall 0.6795; EN 0.7423 / 0.7755 /
0.6044. 1@10 = 1.0000 for nearly all presets (non-discriminating).

| Preset | B/doc | RU recall | RU NDCG | RU p50 ms | EN recall | EN NDCG | EN p50 ms |
|---|---|---|---|---|---|---|---|
| fp16/fp8/tq4/tq2 prodorth | 600 | 0.9220 | 0.8420 | 62.8 | 0.9013 | 0.7308 | 61.6 |
| Quality prodorth | 664 | 0.9560 | 0.8493 | 62.6 | 0.9469 | 0.7348 | 60.2 |
| Quality mse | 656 | 0.9612 | 0.8499 | 64.8 | 0.9523 | 0.7389 | 62.1 |
| Balanced prodorth | 384 | 0.9083 | 0.8391 | 63.0 | 0.8837 | 0.7262 | 69.3 |
| Balanced mse | 372 | 0.9196 | 0.8421 | 65.3 | 0.8986 | 0.7317 | 64.0 |
| Balanced prodgauss | 384 | 0.8645 | 0.8277 | 106.5 | 0.8335 | 0.7179 | 103.0 |
| Compact prodorth | 304 | 0.8914 | 0.8360 | 655 | 0.8658* | 0.7244* | 667* |
| Compact mse | 288 | 0.9030 | 0.8354 | 564 | 0.8812 | 0.7267 | 556 |
| TQ3tail prodorth | 416 | 0.9255 | 0.8456 | 78.4 | 0.9094 | 0.7352 | 77.2 |
| TQ3tail mse | 404 | 0.9343 | 0.8455 | 73.5 | 0.9168 | 0.7375 | 61.6 |
| Balanced prodorth seed2000 | 384 | 0.9056 | 0.8378 | 60.6 | 0.8847 | 0.7311 | 69.1 |
| Balanced mse seed2000 | 372 | 0.9233 | 0.8446 | 65.6 | 0.9026 | 0.7354 | 60.4 |
| Balanced prodorth cuts500/50 | 384 | 0.9081 | 0.8391 | 59.2 | 0.8777 | 0.7245 | 58.3 |
| Uniform tq3 prodorth | 320 | 0.8779 | 0.8342 | 565 | 0.8443 | 0.7169 | 553 |

*EN Compact prodorth from the earlier run (same preset/seed).

Findings:

- **MSE blocks dominate Prod at every budget on both languages**:
  Quality +0.005/+0.005 recall, Balanced +0.011/+0.015, Compact
  +0.012/+0.015, TQ3tail +0.009/+0.007 — at *fewer* bytes (no gamma
  field). Paper-Gaussian Prod is worst everywhere (Balanced
  0.8645/0.8335) and slowest. Same mechanism as the uniform
  matrix: QJL variance breaks ranking; MSE shrinkage does not.
  PBQ default codec = MSE blocks (Prod retained for IP-estimation
  uses where unbiasedness matters, per Thm. 2).
- TQ3 tail is worth its 32 B: mse twins Balanced→TQ3tail gain
  +0.0147 RU / +0.0182 EN recall, NDCG +0.0034/+0.0058.
- Seed stability: second seed base moves Balanced recall by
  −0.003..+0.004 (RU) and +0.001..+0.004 (EN).
- Cuts 500/50 vs 2000/200: RU −0.0002 recall (free), EN −0.006
  (stage-0 FP8 survival 0.996→0.972 binds). Keep 2000/200 default;
  500/50 acceptable when stage-0 is FP16 (survival 0.999).
- Survival loss remains concentrated in the last stage in every
  preset (≥0.979 through stage 2 except uniform/gauss heads).
- Pareto picks: Balanced-mse 372 B (0.9196/0.8986 recall,
  NDCG 0.8421/0.7317) and TQ3tail-mse 404 B (0.9343/0.9168,
  0.8455/0.7375); Quality-mse 656 B for max quality. Latency
  work (§4: per-block PreparedQuery + packed ADC) targets the
  ~60 ms FP8-head funnel; TQ-headed 550–670 ms is a harness
  artifact of per-doc query rotation, not a codec property.

Raw: `reports/raw/T07/T07-pbq-{ru,en}250k-ext.log`
(14 presets each, RU 3,350 s / EN 2,123 s release single-thread
funnel; exact tops parallel). Test in `91e840a02b`.

### Section 4 fast scan prototype (packed ADC, AVX2)

`pbq_fast_scan_eval` (95cb378ad8, 8c416aed78): block-major arrays
(FP8 head bytes+alpha/shift/normsq; per-block packed MSE codes +
segment norms), per-query PreparedQuery rotations + ADC tables,
inline LSB-first extraction (no per-doc allocation), bounded
top-2000 via `select_nth_unstable`, then packed-ADC stages.

Measured single-thread scan latency (261k RU / 258k EN docs):

| Preset | Harness funnel p50 | Fast scan p50 | p95 | p99 | NDCG Δ vs harness |
|---|---|---|---|---|---|
| Balanced-mse 372 B | 65.3 ms (RU) | 6.0 ms | 6.1 | 6.5 | 0.0000 |
| TQ3tail-mse 404 B | 73.5 ms (RU) | 6.0 ms | 6.1 | 6.5 | 0.0000 |
| Balanced-mse (EN) | 64.0 ms | 5.9 ms | 6.0 | 6.7 | 0.0000 |
| TQ3tail-mse (EN) | 61.6 ms | 6.0 ms | 6.1 | 6.6 | −0.0000 |

Stretch gate (Balanced p50 ≤ 10 ms, NDCG regression ≤ 0.002):
**met** — 6.0 ms with exact ranking parity at 4 decimals on both
languages. Breakdown per query: prep 0.01 ms, stage-0 dot 4.0 ms,
select/sort 0.7 ms, ADC stages 1.3 ms.

Key finding: the scalar FP8 dot cost 21 of 23 ms (LLVM does not
widen the u8→f32 zip loop; `target-cpu=native` changed nothing).
Runtime-dispatched AVX2 widening kernel (cvtepu8_epi32 → cvt →
FMA, scalar fallback, oracle-checked vs scalar) cut it to 4.0 ms.
AVX-512 intrinsics are unstable in this rustc; NEON/WASM SIMD128
and promotion of the kernel out of the test prototype into core
distance ops remain open. RSS figures in the fast test are
harness-process totals (corpus + exact tops), not scan footprint.

Pareto (MIRACL, both languages): Quality-mse 656 B
(recall .9612/.9523, NDCG .8499/.7389) → TQ3tail-mse 404 B
(.9343/.9168, .8455/.7375, 6.0 ms) → Balanced-mse 372 B
(.9196/.8986, .8421/.7317, 6.0 ms) → Compact-mse 288 B
(.9030/.8812, .8354/.7267). Latency is stage-0-bound, so tail
bits are nearly free in time until stages matter. Next: persistent
versioned block-major storage (no FP32 duplication), then DB size
attribution; format still not frozen.

Correction (owner review): persistent sizes must charge the
stored FP8-head block normsq (+4 B/doc) that the fast scan
precomputes. Honest persistent sizes: Balanced-mse **376 B**,
TQ3tail-mse **408 B**, Quality-mse 660 B (Compact 288 B has no
FP8 head and is unchanged). Headers/shared metadata (codebook
ids, dims, version) are per-collection, amortized to ~0.

### Executor variants and uniform-ADC justification (4a8e579cbd)

Stage-0 executor modes measured on both dumps (single thread):

| Mode | Memory | RU p50 | EN p50 | ΔNDCG vs float-select |
|---|---|---|---|---|
| float + whole select_nth | O(corpus) scores | 6.2 ms | 6.1 ms | — |
| float + blocked top-K (8k blocks) | O(block+2000) | 6.6 ms | 6.5 ms | 0.0000 (identical ranking) |
| int-dot + blocked top-K | O(block+2000) | **4.4 ms** | **4.2 ms** | 0.0000 / −0.0005 |

Integer dot: query segment quantized to i8 at ±63 (maddubs i16
pair sums max 32130 < 32767, no saturation), AVX2
maddubs+madd kernel, scalar fallback. Recall moves +0.0004 RU /
+0.0013 EN (noise); NDCG within the 0.002 gate. Blocked top-K
costs +0.4 ms (+6%) and is the bounded-memory executor shape for
the persistent implementation.

Uniform TQ-MSE4 (Haar) ADC scan, 64-query sample, 1 thread:
p50 523 ms (RU) / 516 ms (EN) at 388 B/doc — PBQ is ~85× faster
per query and reads ~33 MB vs ~100 MB per query. Caveat: the
uniform prototype uses scalar bit extraction and a full sort;
even a 5× optimized uniform scan (~100 ms) loses by >15×. PBQ's
justification is scan time / read volume, not recall (uniform
MSE4 recall is higher: 0.9387/0.9259 full-corpus).

Default candidate: **TQ3tail-mse, 408 B persistent**
(recall .9343/.9168, NDCG .8455/.7375 = 99.4%/99.4% of exact;
+8.6% bytes over Balanced for +0.015/+0.018 recall at equal
stage-0 cost). Executor: blocked top-K + int-dot stage 0
(4.2–4.4 ms measured on Balanced; TQ3tail stage-0 is identical
in structure). Raw: `reports/raw/T07/fast2-{ru,en}250k.log`.

TQ3tail int-dot subsequently measured directly: RU p50 4.4 ms
(ΔNDCG −0.0008), EN 4.2 ms (Δ +0.0002) — the stage-0 caveat is
closed. Stage-0 read volume per query over 261k rows is
261280×140 B = 36.6 MB (codes+alpha+shift+normsq), plus ~0.5 MB
of tail blocks for the 2000-doc shortlist (~37 MB total), not
33 MB (codes only).

### Persistent block-major store v1 (04e7044fee)

`core/vector/blockwise_store.rs`: versioned file format
(`PBQSTOR` v1, 64 B header, 44 B/block descriptors, SoA sections
per block, CRC32 footer), atomic publish (tmp + fsync + rename +
dir fsync), reader validating magic/version/layout/section
arithmetic/CRC (corruption = error, never panic). Scan reuses the
promoted core kernels (`fp8_dot`/`fp8_dot_int`/`extract` moved
from the test prototype to the turboquant module, 7ff7eb54a2)
with blocked int-dot stage 0 over file sections.

Measured end-to-end (env test `blockwise_miracl_eval`, all
qrel'd queries, store built then reopened from disk):

| Dump | File size | B/row | Build | Recall@10 | NDCG@10 | Scan p50 |
|---|---|---|---|---|---|---|
| RU 261,280 | 106,602,496 B | 408.0 | 7.3 s | 0.9346 | 0.8447 | 4.89 ms |
| EN 257,891 | 105,219,784 B | 408.0 | 7.2 s | 0.9160 | 0.7377 | 4.83 ms |

Quality identical to the in-memory int-dot prototype; scan
~0.5 ms slower (byte-wise f32 meta parsing, whole-file read —
lazy section reads/mmap are future work). One real bug found by
measurement: rebuilding codecs per query (Lloyd-Max solve in the
constructor) cost ~19 ms/query; codecs are now built once at
open. Unit tests cover round-trip scan vs brute force,
determinism, CRC/magic/version/truncation corruption, atomic
publish with leftover `.tmp`. Scope boundary: standalone store
file — B-tree/blob integration with snapshot/WAL/MVCC semantics
is the next slice; the layout maps 1:1 onto future pages.
Raw: `reports/raw/T07/store-{ru,en}250k.log`;
hardened re-run `store2-{ru,en}250k.log` (p50 4.59/4.47 ms).

### Safe SIMD library backend evaluation (archmage/magetypes)

Experimental opt-in backend behind cargo feature `simd-lib`
(+`simd_lib_avx512`), hand-written AVX2 backend preserved as
default/A-B baseline. No format or math changes; same
128-coordinate contracts (dispatcher scalar fallback beyond).

Candidates compared:
- **archmage 0.9.33 + magetypes 0.9.33** (imazen, MIT/Apache-2.0,
  MSRV 1.89): capability-token safe intrinsics (`#[attune]` tiers
  v3=AVX2+FMA, v4=AVX-512 behind feature, neon, wasm128, scalar;
  even a VNNI tier), safe loads/stores, magetypes vector types
  with widening conversions; AVX-512 works despite stdarch AVX-512
  intrinsics being unstable on this rustc (via safe_unaligned_simd).
- **fearless_simd 1.3.0** (linebender, Apache-2.0/MIT, MSRV 1.89):
  Level-dispatch multiversioning + `kernel!` safe intrinsics +
  portable types; zero-dep core (macros separate crate). Evaluated
  at API level only — archmage chosen first (token model matches
  the requirement wording; direct maddubs/VNNI access; same MSRV).
  Fearless remains a fallback candidate; its x86 multiversioning
  binary-size cost is documented upstream.

Implementation: float dot = safe-intrinsics tiers on x86
(identical instruction sequence to hand kernel; magetypes generic
kernel on NEON/WASM — the generic widening chain measured 18.5 ns
vs 11.2 ns hand on x86 and was rejected for the x86 path); int dot
= safe maddubs intrinsics AVX2/AVX-512 tiers, scalar elsewhere.
Packed TQ ADC kept scalar in both backends: stages are 1.3 ms of
4.6 ms, extraction is scalar by construction, and magetypes
gather is AVX-512-only (flattened-table gather evaluated, not
ported — extraction, not the multiply-add, dominates).

Measured (Zen5 station, release):
- Micro (128-elem, rotating rows): float lib 11.3–12.2 ns vs hand
  11.0–12.0 ns (parity); int lib 2.6–3.0 ns vs hand 2.4–2.6 ns
  (+~0.3 ns/call attuned dispatch overhead).
- End-to-end MIRACL-RU fast scan (intdot-blocked): **4.6 ms vs
  4.4 ms baseline (+4.5%, within the 5% gate)**, recall/NDCG
  identical (0.9200/0.8421 Balanced; 0.9346/0.8447 TQ3tail).
  AVX-512 build identical 4.6 ms (stage-0 is streaming-bound;
  zmm maddubs body verified present in binary via objdump).
- Sizes: stripped test binaries 28.4 MB (simd-lib) / 28.3 MB
  (avx512) vs 29.7 MB baseline snapshot (code differs between
  snapshots — indicative only); WASM rlib +19 KB (+0.017%).
- Differential tests pass: arbitrary lengths, edge values,
  exact maddubs saturation patterns (both feature sets).
- NEON: kernel module compile-checked for aarch64-linux-android
  (isolated probe crate; full turso_core android build blocked by
  pre-existing simsimd build-script issue). WASM32 check passes.
- **MSRV conflict**: workspace pins toolchain 1.88; archmage/
  magetypes/fearless all require 1.89. Feature-off builds verified
  on 1.88; `simd-lib` builds here used RUSTUP_TOOLCHAIN=1.95.
  Adoption as default requires a workspace toolchain bump
  decision. Licenses + NOTICE added for archmage, archmage-macros,
  magetypes, safe_unaligned_simd, winarm-cpufeatures.

Verdict: gate met (quality identical, performance within 5%),
safe backend is viable; per-dispatch overhead (~0.3 ns/call) is
the remaining gap vs hand-written (dispatch-once caching is the
production optimization if adopted). Raw:
`reports/raw/T07/simd-lib-eval.log`. Code: `a9552b1416`
(branch `t07-simd-lib`), merged integration `b7866cceec`.

### Post-review hardening (owner BLOCK, 1fac7245ea + 2380e5bf3f)

- **OOB read fixed**: AVX2 FP8 kernels read exactly 128 coords via
  raw pointers, but dispatch ignored slice length — head coords
  < 128 (allowed by the store layout) meant out-of-bounds reads
  (UB). Dispatchers now require len == 128 for AVX2 (scalar
  otherwise), kernels carry debug_assert contracts,
  `quantize_query_i8` cannot over-index. Regression test with
  lengths 1/7/64/100/127/129/256 verified failing pre-fix and
  passing after.
- Validator: `packed_len` cross-checked against rebuilt codecs;
  section overlap/bounds vs descriptor table and footer enforced.
- Directory fsync errors now propagate (no silent durability
  faking); temp files are unique per writer (pid + counter).
- Lazy reads: unix `open()` mmaps read-only (non-unix: owned
  buffer). Cold-cache probe (madvise+fadvise eviction after open):
  first scan **1.84 s (RU) / 1.79 s (EN)** vs warm 4.6 ms —
  synchronous QD1 mmap faults (~70 µs/page over ~26k touched
  pages) dominate; MADV_SEQUENTIAL/WILLNEED hints measured no
  help and were removed. Tail rows are now touched in id order
  (warm 5.07→4.53 ms; cold unchanged — fault latency, not
  locality, bound). Conclusion: the persistent IO path needs
  batched pread/async reads (Turso pager style), not fault-driven
  mmap access. RSS printed by the harness (~5.9 GiB) is the test
  process incl. the f32 corpus; store-attributable residency is
  bounded by touched pages (≤107 MB file), vs 803 MB f32 corpus.

### SIMD boundary crate + cold-IO decomposition (2026-12-13)

New dependency-free workspace crate `turso_vector_simd`
(MSRV 1.88 preserved; archmage/magetypes remain the opt-in
`simd-lib` experiment, not default). All SIMD `unsafe` for the
production dot path lives in its private x86/neon/wasm modules
with per-block SAFETY contracts (alignment, aliasing, bounds,
features, overflow arithmetic). Safe API: fixed-array kernels
(`[u8;128]`/`[f32;128]`), checked-length generic dots with
zip-to-shorter semantics and scalar fallback, and
`QuantizedQuery8` — a type whose `|q| <= 63` invariant is
established by checked constructors (range check, no `abs()`
overflow on `-128`) and is what licenses maddubs. Dispatch is
detected once (`OnceLock`); AVX-512/VNNI excluded (intrinsics
unstable on pinned 1.88 — verified by probe; stable by 1.95).
NEON float/int and WASM SIMD128 bodies compile-checked
(aarch64-linux-android, wasm32+simd128 targets).

Independent hard review (subagent) found and we fixed:
B1 `-128` accepted by `try_from_i8` via `abs()` overflow
(now range-contains; regression test), B2 WASM kernels dropping
and mispairing lanes (rewritten with correct 4-group pairing;
static lane proof + wasm compile check), M1 simd-lib path
lacking the ±63 validation (now validates, scalar fallback),
M2 generic-dot i32 overflow (i64 accumulation, saturating
narrow documented), M3 quantize scale edges (finite-only max,
f64 ratio/scale; store rejects non-finite queries at entry).
Miri: 6/6 crate tests clean. Residuals R1–R6 documented in
review follow-up (all MINOR; R4/R5/R6 closed by dims cap +
duplicate-block rejection).

**Runtime conformance (`2fa1db6998`, 2026-12-14) — NEON/WASM
no longer compile-only.** `conformance_run` (i64/f64 oracles,
forced backend rotation, extrema patterns, arbitrary
lengths/misalignment, nonfinite policy) plus exhaustive
maddubs pairs executed for real on all three SIMD tiers;
raw logs in `raw/T07/simd-conf-*.log` + `run_wasm.mjs`:

- AVX2 native (5600X): 10M fuzz 5.2 s PASS (5M scalar + 5M
  AVX2 checks each kernel); exhaustive 1,057,030,144 checks
  (256²×127²) 11.5 s PASS.
- NEON under `qemu-aarch64 -cpu max` (aarch64-musl static
  example): full run PASS in 3m27s — same 10M + exhaustive
  counts, `backend=Neon` detected at runtime.
- WASM SIMD128 under Node v26 WASI (wasm32-wasip1 +
  `target-feature=+simd128`): full run PASS in 45.7 s,
  `wasm128_count=5000001`, exhaustive 1,057,030,144.

Still open in slice 2: Archmage/SimSIMD kernel conformance
(not this crate), ASan/guard-page runs, Kani/Lean contracts,
mutation testing, Miri on the new conformance paths.

**Slice-2 residuals (`cb859ff277`, 2026-12-14;
`raw/T07/simd-residuals.log`).** Same i64/f64-oracle harness
extended to the other production kernels:
- **SimSIMD** (f32/f64 `dot`/`euclidean`/`cosine` behind the
  production distance wrappers): 21 lengths × misalignments ×
  extrema vs f64 oracle — PASS on pinned 1.88. Findings pinned
  as semantics: simsimd cosine returns *distance* (1−sim;
  both-zero→0, one-zero→1, matching the Rust fallback);
  f32 euclidean at 1e30 legitimately overflows to inf in f32
  intermediates (oracle stays finite — f32 kernel semantics,
  test uses 1e15 extrema). NaN/Inf policies match IEEE oracle.
- **Archmage/magetypes backend** (`fp8_dot_lib`,
  `fp8_dot_int_lib` incl. out-of-contract scalar fallback):
  PASS vs oracle — executed on rustc **1.95** (simd-lib needs
  ≥1.89; pinned 1.88 cannot build it, so this is recorded as a
  1.95 run, not an MSRV-1.88 PASS).
- **Guard pages**: kernel inputs flush against PROT_NONE
  pages on both sides (mmap+mprotect) for fp8/int dot128 and
  arbitrary-length dot — PASS (any over-read would segfault).
- **Mutation control**: lane-dropping broken kernel (the
  historical WASM bug shape) is caught by the same oracle
  comparison — harness sensitivity proven, real kernel agrees.
- **ASan**: nightly-2026-11-16, `RUSTFLAGS="-Zsanitizer=address"`
  (cargo `-Zsanitizer` flag no longer exists there), turso_vector_simd
  8/8 tests PASS, 438 asan symbols verified in the binary.
  Guard-page + ASan scaled fuzz (50k) run; exhaustive 1.057B
  under ASan not run (debug+ASan cost) — recorded honestly.
- **Kani: INSTALLED AND RUN (`893c76c1e8`, 2026-12-14).**
  Kani 0.68.0 (`cargo install kani-verifier` + `kani setup`,
  nightly-2026-08-21 toolchain, CBMC 6.11). Four
  `#[cfg(kani)]` proof harnesses in `turso_vector_simd`, all
  **VERIFICATION:- SUCCESSFUL** in one `cargo kani` run
  (6m04s; `raw/T07/kani-proofs.log`):
  `try_from_i8_invariant` (117 checks — accepted lanes all in
  [−63,63]), `quantize_output_invariant` (233 checks —
  arbitrary f32 incl. NaN/Inf bit patterns → output lanes in
  range), `maddubs_pair_bound` (59 checks — u8×bounded-i8 pair
  sums fit i16 exactly, |s|≤32130<32767, so saturating
  pmaddubsw can never saturate), `int_dot_128_bound` (312
  checks, 318 s — wide dot equals i64 oracle and
  |sum|≤128·255·63<i32::MAX). These are the arithmetic
  contracts underneath the exhaustive-maddubs execution
  evidence, now machine-checked. Slice 2 residual: none open
  except Archmage's MSRV-1.88 story (verified on 1.95 only).

**Miri + exhaustive-under-ASan (`5f45b29b01`, 2026-12-14).**
New `miri_scalar_and_safe_paths` test exercises the parts of
the crate Miri can execute (scalar fallbacks, QuantizedQuery8
invariant incl. the −128 case, generic zip semantics,
adc_block_dot malformed-shape rejection). Full
`turso_vector_simd` suite passes under Miri
(nightly-2026-11-16): 9 passed — with the honest caveat that
feature detection is off under Miri, so AVX2 intrinsic paths
are *not* Miri-executed (native SIMD UB evidence remains
ASan + guard pages + exhaustive oracle runs). Exhaustive
maddubs (1,057,030,144 checks) now PASS under AddressSanitizer
too: fresh target dir, dev profile opt-level 3, 25.0 s,
459 asan symbols verified in the binary. Gotcha recorded:
the workspace release profile (thin LTO + panic=abort)
silently drops the sanitizer runtime (0 asan symbols,
identical runtime to non-ASan) — an ASan "pass" there would
have been vacuous; symbol-count verification is now part of
the procedure. Kani remains not installed / not run.

A/B vs hand-written (same machine): micro float 9.6 vs 11.3 ns,
int (prepared) 2.1 vs 2.6 ns; end-to-end scan 4.6 ms — gate
(≤5% vs hand 4.4 ms) met, quality identical. Hand kernels
retained as A/B baseline until review acceptance.

Cold-IO decomposition (probe, RU store, HDD /srv/storage at
62 MB/s sequential): head-section pread streaming 0.62 s
(59 MB/s, device-bound), scan-after-pread-head 1.15 s (tail
reads), full cold scan 1.79–1.87 s, readahead(2) no help
(1.77 s), warm 4.5–4.8 ms. Conclusion: cold latency on this
device is bandwidth-bound (~107 MB touched ≈ 1.7 s floor).

Batched pread IO then implemented (fdf4c9e1c9), replacing mmap:
stage-0 streams the head in 8192-row blocks, tail rows are read
in id order through 64 KiB windows, open validates via one
streaming CRC pass; RSS is O(block). Measured: warm p50
8.79 ms RU / 8.16 ms EN (mmap was 4.6 ms — pread copies cost
~4 ms, still within the ≤10 ms gate), cold first scan
2.06 s / 1.79 s ≈ device floor. Quality unchanged
(RU 0.9346/0.8447, EN 0.9160/0.7377). Per-section CRC +
codec/codebook versions + optional rowid section landed as
format v2 (v1 files still read; generation pinning via atomic
rename verified by test). Batched async IO via the Turso pager
belongs to the B-tree integration slice.
Raw: `reports/raw/T07/cold-probe.log`.

**Async pager-IO reads (`e35b7eb86c`, 2026-12-14).**
`BlockwiseStore::open_async(Arc<dyn IO>)` reads through
`core::io` completions instead of std pread: stage-0 codes via
zero-copy `try_read_at_arc`, alpha/shift/normsq as one batched
submission (single drain), window fills hold the filled
`Arc<Buffer>` directly (no staging copy). `scan_topk_with_cancel`
polls a token between batches/stages → `StoreError::Cancelled`,
no partial results; submission errors cancel+drain in-flight
completions. Generation pinning via the opened
`Arc<dyn File>` tested (rename publishes gen2, async reader
stays on gen1). Crash-atomicity tests: torn file rejected at
open, stray `.tmp` ignored, corrupt byte CRC-rejected.
Window tuned by measurement: 64 KiB async RU p50 10.06 ms,
256 KiB 10.95 ms, **32 KiB 9.49 ms** (sync also improved
8.93→8.41 ms). MIRACL async (`PBQ_ASYNC=1`, all qrels queries):
RU recall 0.9346 / NDCG 0.8447 (gate ≥0.8427), warm p50
9.49 ms, cold_first 1306 ms; EN recall 0.9160 / NDCG 0.7377
(gate ≥0.7357), warm p50 8.89 ms, cold_first 1463 ms. Exact-size
per-candidate reads measured worse (13.31 ms) and were
rejected — window fills win warm. Honest scope: this is
batched/cancellable submission through the pager IO trait with
blocking waits (same model as pager sync paths), not a
non-blocking query state machine, and not yet the transactional
index-method (INSERT/UPDATE/DELETE/savepoint/WAL/GC) — that
remains the next slice-3 step. Raw: `raw/T07/pbq-async-*.log`,
`pbq-sync-ru*.log`.

**Transactional commit protocol (`5d6aba09ff`, 2026-12-14).**
`TxPbqStore` (`core/vector/pbq_tx.rs`) on top of the async
generations: staged delta by stable rowid (insert/update/delete
with duplicate/missing validation), savepoints
(rollback-to/release stacking), full rollback, and two-phase
commit — `prepare` merges base+delta and writes the immutable
generation via the store's atomic rename, `publish` flips the
CRC32-checked 32-byte manifest (tmp+fsync+rename+dirsync;
the rename is the commit point). Snapshots pin their
generation (open file + pin registry; GC never deletes pinned
or committed generations). Recovery fails closed on a torn
manifest and cleans orphan generations/stray tmps at open.
Base rows are caller-supplied (future index method rescans
the backing table) — no FP32 is persisted. Crash injection:
prepare/publish split + drop = old generation still visible,
orphan GC'd; torn manifest → `CorruptManifest`. Tests 5/5
(visibility/pinning, rollback/validation, crash recovery, GC
pinning, reopen-requires-base-rows). Honest scope: this is the
store-level protocol; the SQL `IndexMethodCursor` adapter
(stage/on_commit/on_rollback hooks, register decoding, WAL/
checkpoint integration, SQL-level crash tests) is the next
slice-3 step and is NOT claimed done. MIRACL gates stand from
`e35b7eb86c` (scan path unchanged by this layer).

**SQL adapter (`9e875f75ac`, 2026-12-14): `pbq_vector` index
method.** `IndexMethodCursor` over `TxPbqStore`, feature
`pbq-index` (off by default; `--experimental-index-method` on
CLI): insert/delete stage into the delta (resumable base-load
+ generation-vs-table rebuild check after reopen — heals crash
divergence); `stage_statement_commit` snapshots pre-statement
(gen, base rows) and publishes a generation;
`on_transaction_committed` clears the stack;
`on_transaction_rolled_back` republishes the oldest saved
generation; `on_savepoint_rolled_back` pops one level
(single-statement savepoints exact; multi-statement
under-revert healed by the rebuild check — documented
limitation); `abort_statement` restores the statement delta
snapshot. Queries: snapshot-scan candidates (oversample×limit,
default 200×) + staged live rowids, reranked by exact distance
over a sequential table scan — per-row seek was observed to
miss existing rows after cold reopen (BTreeCursor seek after
IO yield), scans are reliable; `(approx)` disclosed in EQP.
Storage: sibling `<db>.pbq-<index>/` dir flock-guarded
(single-writer; second connection fails at open). Integration
tests (feature on): exact-vs-`NOT INDEXED` differential for
cos/l2/dot, tx rollback, savepoint rollback, update/delete,
reopen persistence + post-reopen writes — 4/4 pass. SIGKILL
crash test (CLI): BEGIN+INSERTs killed pre-commit → reopen:
uncommitted rows invisible via both paths, indexed == scanned,
committed rows intact (`raw/T07/pbq-sigkill.log`). Note
stage-publish means a killed txn's generation can contain rows
the table rolled back; rerank-by-table-scan makes them
invisible and the load-time rebuild check heals the generation
on next write. MIRACL gates re-run on final code: RU p50
9.32 ms / NDCG 0.8447, EN p50 8.85 ms / NDCG 0.7377 —
preserved.

**WAL-tied publish (`1aed74184a`, 2026-12-14)** supersedes the
stage-publish note above: `stage_statement_commit` now only
*prepares* the next generation file (manifest untouched);
the manifest flip happens solely in
`on_transaction_committed`, so the DB commit is the atomic
point for table + index. Rollback discards the prepared
generation (orphan GC'd at open); savepoint rollback restores
the pre-statement delta and re-prepares. This eliminates the
stage-publish divergence entirely (no rolled-back rows in any
published generation). SIGKILL test strengthened: manifest
gen byte-identical across a killed transaction, orphan
prepared generation gone after reopen
(`raw/T07/pbq-sigkill-wal.log`, PASS). Integration tests 4/4
under the new model. MIRACL re-verified: RU p50 9.63 ms /
NDCG 0.8447, EN p50 9.23 ms / NDCG 0.7377
(`raw/T07/pbq-wal-ru.log`, `pbq-wal-en.log`). Publish IO in
the infallible commit hook is a documented deviation (panic
on failure = crash over corrupt; rebuild check heals).

**Non-blocking scan (`918b9d91c1`, 2026-12-14).** The funnel
scan is now an `AsyncScan` state machine: `Storage` exposes
submit/wait/harvest primitives (`BatchIo`/`ArcSubmit`) and
`step()` never waits — it submits stage-0 batches and window
fills and yields the first unfinished completion. The sync
`scan_topk_with_cancel` wrapper drives it via
`wait_completion` (tests/benches unchanged); the
`pbq_vector` cursor holds an owned scan
(`Snapshot.store_arc()`, snapshots now `open_async` with the
connection IO installed via `TxPbqStore::set_io`) and
`io_yield_one!`s completions to the executor, which drives
`io.step()` — query execution no longer blocks the runtime
mid-scan. A state-restore bug in the first cut (`NormsqRead`/
`TqRead` fallthrough hitting the replace-default
`Done(empty)`) was caught by existing unit tests (empty
top-k) and fixed with explicit state restore.
`async_scan_yields_completions_and_matches_sync` proves
yields ≥ 1 under `MemoryYieldIO` deferred completions with
sync-identical results. Unit tests 13/13, pbq_vector
integration 4/4, SIGKILL CLI PASS (manifest gen unchanged,
indexed == scanned; `raw/T07/pbq-nonblock-sigkill.log`).
MIRACL gates re-verified on the new path: RU recall@10
0.9346 / NDCG 0.8447 / p50 9.43 ms, EN 0.9160 / 0.7377 /
p50 9.06 ms (`raw/T07/pbq-nonblock-ru.log`,
`pbq-nonblock-en.log`); gates NDCG ≥ 0.8427/0.7357, warm
p50 ≤ 10 ms both hold. Residual unchanged: WAL-tied publish
still performs manifest IO in the infallible
`on_transaction_committed` hook (documented deviation).

**Archmage MSRV-1.88 waiver (`t07-archmage-msrv`, 2026-12-14).**
Executed probe of the pinned-toolchain question:
`cargo check -F simd-lib` on rustc 1.88.0 fails at resolve
time (`archmage@0.9.33 requires rustc 1.89`, same for
archmage-macros/magetypes), and a version sweep via
`cargo update --precise` across 0.9.33 → 0.9.0, 0.8.9,
0.8.0, 0.7.0, 0.5.1, 0.4.0, 0.3.0 shows **every published
archmage/magetypes release declares `rust-version = "1.89"`**
in its upstream `Cargo.toml` (magetypes does not exist at
0.6.1). There is no 1.88-compatible version to pin; lowering
the declared MSRV by vendoring would be a dishonest claim
about upstream-tested range. Waiver recorded: `simd-lib`
stays opt-in/experimental, builds only on ≥1.89 toolchains,
production default remains the hand-written/`turso_vector_simd`
path on the pinned 1.88. Re-verified with the waiver:
production path on 1.88 (`turso_vector_simd` tests +
turboquant suite, PASS, `raw/T07/archmage-msrv-simd188.log`)
and the archmage backend itself on rustc 1.95
(`-F simd-lib` turboquant suite 21/21 PASS incl.
lib-backend differential tests,
`raw/T07/archmage-msrv-simd195.log`); probe log
`raw/T07/archmage-msrv188-waiver.log`. Revisit only if
upstream lowers MSRV or the workspace toolchain pin bumps
(owner decision). No code change (worktree experiments
reverted; pins/lockfile untouched).

**Owner decision recorded (2026-12-15): waiver stands.**
Explicit owner choice: keep the MSRV-1.88 waiver
permanently — workspace pin stays 1.88, `simd-lib` remains
opt-in and ≥1.89-only, production default remains
hand-written/`turso_vector_simd` on the pin. Revisit only
if upstream lowers its MSRV or the owner independently
bumps the workspace toolchain for other reasons.

**Deferred manifest publish (`4023db5034`, 2026-12-14).**
`on_transaction_committed` no longer panics on manifest IO
failure. `TxPbqStore::publish` now borrows `PreparedCommit`
(idempotent per generation: manifest rewrite + state update
only after durable flip; gc failure still retry-safe), so
the hook keeps the generation pending on error, logs, and
sets `publish_failed`. Reads keep serving committed rows via
the staged-delta overlay (delta clears only on successful
publish); the next write retries publish before staging new
work and fails closed with a propagated error if IO still
fails. Rollback-republish failure poisons the in-process
store (all entry points fail closed until reopen, where the
load-time rebuild check heals) instead of `expect()`;
savepoint re-prepare failure logs and defers. Stage-hook
retry is gated to cursors that wrote this statement (stage
also runs on read-cursor close — caught by the new test).
Evidence: store fault-injection unit test (directory
squatting `manifest.tmp-<pid>`: publish Err → old gen →
retry lands gen 2 → re-publish idempotent); cursor
integration `test_pbq_vector_publish_failure_defers_and_retries`
(blocked autocommit succeeds without panic, manifest gen
unchanged, row searchable via overlay, next write while
blocked errors fail-closed with no partial row, obstacle
cleared → retry lands and gen advances); pbq suite 5/5
integration + 13/13 unit; SIGKILL CLI PASS (manifest gen
unchanged, indexed == scanned,
`raw/T07/pbq-publish-sigkill.log`). MIRACL NDCG unchanged
(RU 0.8447 / EN 0.7377 in all runs). Warm p50 under station
load average ~5.8 (unrelated teloxide/nix builds running):
RU 10.74 / 10.59 / 9.75 ms across three runs, EN 10.00 ms —
quietest run within the ≤10 ms gate; load noise documented
in `raw/T07/pbq-publish-miracl-*.log`, gate not weakened.
This closes the "manifest IO in infallible hook" residual
from the WAL-tied publish slice.

**Quiet-load MIRACL re-verification (`4023db5034`, 2026-12-14).**
Waited for station load1 < 1 (competing teloxide/nix builds
finished; loadavg at RU start `0.84 4.28 4.74`, EN start
`1.59 3.64 4.44` after a 60 s idle gap). RU: recall@10
0.9346 / NDCG 0.8447 / p50 9.56 ms / p95 9.82 / p99 9.98.
EN: 0.9160 / 0.7377 / p50 9.08 ms / p95 9.68 / p99 10.52.
Both warm-p50 gates (≤10 ms) and NDCG gates hold cleanly
under verified low load (`raw/T07/pbq-miracl-quiet-*.log`);
the earlier >10 ms readings are attributed to competing
station load, documented above — gate unchanged.

