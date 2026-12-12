# T06 — Vector primitives: report

Status: REVIEW (slices 1+2 + bench; review APPROVE-WITH-FIXES applied).
Branch: `t06-vector` on pinned base `0a340583ea`, pushed to fork:
`e26408fcbe` (borrowed IVF scoring with alignment fallback),
`b76d479142` (Float8 AVX2 kernel), `fbc1897c34` (review fixes),
`09cb51234e` (benchmark). Worktree `wt/t06-vector`.

## Findings from audit

- Dense f32/f64 cos/L2/dot already use SimSIMD with runtime dispatch;
  Float8 kernels were scalar and allocation-free already (u64 stats).
- The one per-row allocation in scoring was toy-IVF rescoring
  (`from_slice_owned` x2 per candidate).
- No vector benchmarks existed on the pin.

## Changes

1. Toy sparse IVF rescoring borrows slices when 4-byte aligned,
   owned copy otherwise (f32 sparse accessors assert alignment;
   unconditional borrowing panicked 4/6 IVF tests during development).
2. Shared Float8 statistics kernel (`core/vector/operations/kernels.rs`):
   scalar oracle + AVX2 path (runtime detection, unaligned loads,
   u8->u16 widening, madd i32 lanes flushed to u64 every 32 elements;
   bit-identical u64 results). Cos/dot/L2 share the statistics; L2 uses
   the expanded quadratic form. NaN params propagate as NaN (review F1);
   OnceLock import cfg-gated (review F2).
3. Criterion benchmark `benches/vector_benchmark.rs` (dims 8..1536).

## Evidence (logs reports/raw/T06/)

- Kernels exact-match vs scalar at dims 0..65536 incl. unaligned (3+1 tests).
- Vector unit tests 95 PASS (incl. hostile non-finite alpha NaN test);
  vector sqltests 25/25; toy IVF 6/6; clippy/fmt PASS.
- Quick-mode bench (release, this machine): f8_cos 512d ~103ns vs
  f32_cos (SimSIMD dense) ~66ns; 1536d ~256ns vs ~178ns. Float8 storage
  is 4x smaller; absolute numbers are representation-dependent.
- Review: APPROVE-WITH-FIXES; F1/F2 fixed in `fbc1897c34`.

## Open before T06 VERIFIED

- Full (non-quick) benchmark runs incl. dot/L2 and scan shapes;
  scalar-vs-AVX2 same-representation comparison (bench compares
  representations; kernel exactness is covered by unit tests instead).
- NEON / WASM SIMD128 / no-`simd` compile gates untested on this host
  (scalar fallback by cfg; cross-checks needed in CI).
- AVX-512 dispatch slot absent (SimSIMD covers dense there);
  batched/blocked layouts and prefix scoring beyond borrowed slices
  are follow-ups (T08/T09 territory).
- IVF copy-elimination win unquantified end-to-end (tests verify
  correctness only).

## Release bench rerun (`integration`, quick mode)

`cargo +1.88 bench -p turso_benches --features bench --bench vector_benchmark --locked -- --quick` on current integration: runs clean; per-size tables in `reports/raw/T06/T06-bench-release.log` (e.g. f32_cos/8 ≈ 15.4 ns, f8_cos/8 ≈ 26.7 ns, f32_cos/32 ≈ 18.0 ns). Full (non-quick) bench still deferred.
