# Integration branch — all optimizations together

Branch: `integration` on fork Mar2ianen/turso, from `t00-baseline`
(72974c8045) merging in order: t06-vector, t08-matryoshka (on t06),
t03-hash-agg, t02-distinct, t01-wal-streaming, t14-query-ir,
t04-jsonb, t05-memory, t07-turboquant, t18-batch-compute,
t13-embedding, t11-composite-top-k, t11-ru-tokenizer, t20-recovery,
t21-observability, plus follow-ups t06 multi-arch SIMD + probe,
t18 multi-arch SIMD. Pushed to fork; `t00-baseline` (main) is
unchanged until per-task reviews pass.

Conflicts: only `benches/Cargo.toml` (multiple [[bench]] entries
inserted at the same anchor by t06/t07/t08/t18) — resolved by keeping
all entries. No semantic/code conflicts; everything else merged clean.

## Verification on integration branch (logs reports/raw/INTEGRATION/)

- `cargo check --workspace --locked` PASS (incl. memory-benchmark
  after T05 gating).
- `cargo test -p turso_core --lib` PASS 2014 passed / 10 ignored.
- Clippy turso_core `-D warnings` PASS; fmt PASS.
- Targeted integration: checkpoint_crash 8/8, hash_agg_spill PASS,
  toy_vector_sparse_ivf 6/6, ru_stem PASS.
- Sqltests: constant-folding, vector, distinct, fts — all PASS.

## AVX-512 execution verification (remote machines)

SSH: new-laptop = chechulin@192.168.0.146 (Ryzen AI 9 H 365, Zen5,
30 GiB), old-laptop = chechulin@192.168.0.143 (Ryzen 7 8745H, Zen4,
19 GiB). Both expose AVX512F+BW. Static musl probes
(kernels f8_stats + batch sum/count) built with
`RUSTC_BOOTSTRAP=1 --features simd,avx512` on pinned 1.88:

- simd-probe correctness OK on both (AVX-512 path dispatched).
- probe-t18 (batch sum/count) PROBE-OK on both.
- turso_core vector tests (95) PASS on Zen5 with `--features avx512`;
  kernels tests (4) PASS on Zen4 (build in ~/t06-test; /tmp is a
  small tmpfs on old-laptop — Disk quota exceeded on first attempt).
- Timing (f8_stats, medians vary run to run with system load):
  Zen5 512d mean 127-189 ns, Zen4 512d mean 111-115 ns;
  local AVX2 (5600X) 512d ~135 ns. VmHWM probe RSS ~0.5 MiB.
  Raw logs: reports/raw/T06/remote-avx512.log.

Caveats: AVX-512 code requires the opt-in `avx512` feature +
bootstrap on stable 1.88 (stdarch AVX-512 unstable there); default
builds are unaffected. QEMU TCG cannot execute AVX-512 (verified:
falls back to AVX2), hence remote machines for execution proof.
NEON verified under qemu-aarch64 (musl static probe, exact match);
WASM SIMD128 verified under node (exact match).
