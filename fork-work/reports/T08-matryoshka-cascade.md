# T08 — Matryoshka cascade: report

Status: REVIEW (slice 1; review APPROVE-WITH-FIXES — required fixes were already implemented in `25d5133518` heap/norm/pruning-test changes, reviewed commit was the pre-fix parent).
Branch: `t08-matryoshka` = `38f31d228e` + `25d5133518` stacked on T06 branch tip
`09cb51234e` (needs T06 kernels), pushed to fork. Worktree
`wt/t08-matryoshka`.

## Audit conclusions

- EmbeddingGemma is genuinely MRL (768 native; lab RuBQ vectors are a
  renormalized 512-d slice, prefixes 128/256 valid, 768 not
  recoverable from the artifact). e5-small has no MRL evidence and is
  treated strictly as a non-MRL control.
- Prefix scoring must renormalize: audit measured Gemma@128
  NDCG@10 0.665 renormalized vs 0.440 raw dot (300q subset).
- Float8 prefix stats are additive; the coordinate-count term must
  use prefix length k, not full dims.
- TurboQuant (T07) global rotation mixes all coordinates: its first
  k codes are a rotated-domain partial score, not an MRL prefix
  quantization. Blockwise rotation would be a new variant, not
  original TurboQuant. Documented in module docs.

## Slice 1 changes (`core/vector/matryoshka.rs`, unwired)

- `prefix_cosine_f32` (renormalized, existing zero conventions),
  `prefix_cosine_f8` (global alpha/shift, d=k).
- `cascade_topk_dot`: ExactBounded branch-and-bound (Cauchy-Schwarz
  suffix bound, exact rerank) and ApproxTopN (labeled approximate).
- Corpus preprocessor `fork-work/bench/t08/preprocess_dump.py` (on
  branch) converts lab npz+qrels to raw dumps in /tmp (never committed).
- Env-gated ignored corpus test (T08_CORPUS_DIR), single-pass scoring.

## Evidence (logs reports/raw/T08/)

- Unit tests 4 PASS: renorm invariance, f8-vs-dequantized oracle at
  k=8/32/64, ExactBounded == brute force (10 trials, 512d, prefix128),
  approx/errors.
- Corpus eval Gemma512 (release, 30 qrel'd queries, full 56,826 corpus):
  NDCG@10 full 0.769, @128 0.674, @256 0.750; survival@100 (exact
  top10 retained in prefix-128 top100) 0.960; ExactBounded survivor
  fraction 1.0000 — the CS bound prunes nothing at prefix 128 on
  unit vectors (honest negative result; ApproxTopN is the practical
  mode). e5 control Rust run timed out (compile+eval >900s); audit
  python numbers (300q: NDCG@128 renorm 0.601, survival 0.849) stand
  as the control reference, labeled preliminary.
- Clippy/fmt PASS; bench compiles (matryoshka_cascade_benchmark).

## Open before T08 VERIFIED

- Independent review done (APPROVE-WITH-FIXES on pre-fix commit; fixes verified present in `25d5133518`). Corpus NDCG uses linear gain; e5 Rust corpus run explicitly not completed (timed out, audit python numbers only).
- e5 control via Rust corpus test (rerun with longer budget or
  reduced queries), 768-d evaluation needs re-embedding (no artifact).
- Per-prefix independent Float8 quantization variant (b), mixed
  precision 8/4/4/2 allocations, PCA comparison — goal-listed
  comparisons not yet measured.
- TurboQuant blockwise variant design (separate slice, must not be
  labeled original TurboQuant).
- Index-method/planner integration (future home after Pareto data)
  and survival curves at 512 cutoff / candidate counts {100,1000}
  bench numbers beyond compile check.
