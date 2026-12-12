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
