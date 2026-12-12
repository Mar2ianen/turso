#!/usr/bin/env bash
# Run on an AVX-512 machine with this repo checked out (any worktree):
#   bash fork-work/bench/simd-probe/run_remote.sh
# Builds the standalone kernel probe with the avx512 feature and runs
# correctness + timing (percentiles, throughput, VmHWM RSS).
set -euo pipefail
cd "$(dirname "$0")/../../.."
echo "== host =="
uname -a || true
grep -m1 "model name" /proc/cpuinfo || true
grep -m1 flags /proc/cpuinfo | tr ' ' '\n' | grep -E "^avx512" | sort -u || true
echo "== build (RUSTC_BOOTSTRAP=1 for stable-1.88 stdarch AVX-512) =="
RUSTC_BOOTSTRAP=1 cargo build --release --manifest-path fork-work/bench/simd-probe/Cargo.toml --features simd,avx512
echo "== run =="
./target/release/simd-probe || cargo run --release --manifest-path fork-work/bench/simd-probe/Cargo.toml --features simd,avx512
