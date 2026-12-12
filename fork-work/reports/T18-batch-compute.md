# T18 — Batch Compute API: report

Status: REVIEW (slice 1; review APPROVE-WITH-FIXES applied: row-wise filter, NaN top-k keying, bench composition fix, comparative bench).
Branch: `t18-batch-compute` = `07af2ff466` on pinned base
`0a340583ea`, pushed to fork. Worktree `wt/t18-batch`.

## Audit conclusions

- Pin has no columnar/vectorized execution; VDBE is per-row register
  machine (17 hot opcodes inlined, rest fn-pointer dispatch).
- Machine has AVX2+FMA, no AVX-512; Vulkan GT 1030 present but GPU
  deps would violate CPU-only/no-new-mandatory-deps; WASM std not
  installed; OpenCL loader only (NVIDIA), no ROCm/HIP/WebGPU tooling.
  GPU/WASM kernels deferred with reasons recorded.

## Slice 1 changes (new `core/batch_compute/`)

- Storage-independent kernel API over `&[f32]`: validated `F32Batch`,
  filter selection, row projection/gather, `distance_batch`
  delegating to existing f32 slice kernels (new `pub(crate)` wrappers
  preserving zero-vector conventions; Dot returns raw positive dot),
  naive `reduce_sum`/`count_gt`, bounded `top_k_smallest`
  (total_cmp ordering, NaN last, index tie-break).
- AVX2 paths for sum/count under `simd` feature + runtime detection
  (T06 pattern, cfg-gated OnceLock); scalar oracles always retained.
  Visibility: `pub` only under bench/fuzz (vdbe pattern), `pub(crate)`
  otherwise with staged dead_code allow.
- Module docs state semantics boundaries: no affinity/NULL/KBN
  semantics; caller must supply decoded non-NULL typed columns.
- Criterion bench vs per-row proxy loop (labeled proxy, not VDBE).

## Evidence (logs reports/raw/T18/)

- Unit tests 7 PASS in both default and `--no-default-features
  --features baseline` builds (length sweep 0..1536, non-finite,
  shape validation, distance vs per-row kernels, top-k vs sorted
  oracle incl NaN-last, zero-vector cos conventions both-zero 0.0 /
  one-zero 1.0).
- Clippy PASS (both visibility modes compile via bench check).
- Bench: compiles under `--features bench` (target gated); quick
  comparative run 4096x384: distance_batch_cos ~175 us vs per-row
  proxy ~213 us; sum AVX2 ~64 us vs scalar ~1021 us.

## Open before T18 VERIFIED

- Independent review (pending).
- Comparative bench numbers (batch vs per-row proxy) beyond the one
  quick case; scalar-vs-AVX2 same-representation isolation.
- Planner/VDBE integration slice with differential SQL tests
  (affinity/NULL/KBN bridge for reduce, validity bitmap) — the
  acceptance criteria (end-to-end latency, CPU/GPU crossover) need it.
- NEON/WASM-SIMD128 kernels (scalar fallback correct today);
  GPU backends as optional features only.

## Multi-arch re-review fixes (`b3c574ad47`)

Re-review of `4dea699de6`: APPROVE-WITH-FIXES. Kernel math verified on all four paths (NEON `/1020` divisor fix correct by inspection; count bit-exact incl. NaN semantics; sum tolerance-equivalent only, correctly claimed). Fixes applied: `avx512` feature attr + kernels gated on `any(nightly, avx512_unstable)` so stable `--all-features` compiles again (same gating fix applied to T06 `5ddd4f2b43`); OnceLock import cfg narrowed; SAFETY/docs restored. Evidence now retained in `reports/raw/T18/`: `probe-wasm.log` (node PROBE-OK), `probe-neon2.log` (fresh qemu-aarch64 PROBE-OK), `probe-avx512-laptops.log` (x86_64-musl probe with zmm instructions executed PROBE-OK on Zen5 + Zen4 via SSH — AVX-512 execution now proven, not just compiled). Note: `prop_vector_distance_cos_dense_vs_sparse` (pin quickcheck) flaked once on t06-vector and passes on rerun in both feature modes.
