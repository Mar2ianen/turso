#!/usr/bin/env bash
# T16 compiler-PGO experiment (slice 1): baseline release vs release+PGO
# for the tursodb CLI, trained on T21 seed 1729, evaluated held-out on
# T21 seed 3737. No repo profile changes; binaries stay outside git.
# Usage: run_pgo.sh [baseline|instrument|train|use|eval|all]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$ROOT"
export CARGO_BUILD_JOBS=4
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/home/arch/turso-work/.shared-target}"
OUT="$ROOT/fork-work/bench/t16/out"
RAW="$ROOT/fork-work/reports/raw/T16"
mkdir -p "$OUT/release" "$OUT/instrument" "$OUT/pgo" "$OUT/train" "$RAW"
PROFDATA_SYSROOT="$HOME/.rustup/toolchains/1.88-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin"
PROFDATA="$PROFDATA_SYSROOT/llvm-profdata"

# Replicate .cargo/config.toml linux-gnu rustflags (RUSTFLAGS env would
# override them); CARGO_ENCODED_RUSTFLAGS is additive with config target
# rustflags only if we include every flag ourselves.
BASE_FLAGS=$(printf -- '--cfg=tokio_unstable\x1f-C\x1flink-args=-Wl,--warn-unresolved-symbols\x1f-C\x1flink-args=-Wl,-z,nodelete')

disk_guard() {
  local free_gb
  free_gb=$(df -BG / | tail -1 | awk '{print $4}' | tr -d 'G')
  if [ "$free_gb" -lt 25 ]; then
    echo "disk guard: ${free_gb}G free < 25G, aborting" >&2
    exit 1
  fi
}

build_stage() {
  local name="$1"; shift
  local log="$RAW/build-$name.log"
  echo "=== stage $name: $(date -u +%FT%TZ) ==="
  disk_guard
  local t0=$SECONDS
  if ! "$@" > "$log" 2>&1; then
    echo "stage $name FAILED; see $log" >&2
    tail -20 "$log" >&2
    exit 1
  fi
  echo "stage $name ok in $((SECONDS-t0))s"
}

copy_binary() {
  local dest="$1"
  cp "$CARGO_TARGET_DIR/release/tursodb" "$dest/tursodb"
  sha256sum "$dest/tursodb" | tee "$dest/tursodb.sha256"
  stat -c "bytes=%s" "$dest/tursodb"
}

baseline() {
  build_stage baseline cargo +1.88 build --release -p turso_cli --locked
  copy_binary "$OUT/release"
}

instrument() {
  # NOTE: -Cprofile-generate binaries segfault in compiler-rt profile
  # flush at exit on this codebase (1.88 and 1.95, +/-LTO/mimalloc);
  # -Cinstrument-coverage writes mergeable profraw and is used instead.
  # The merge/use stages consume the same LLVM profdata format.
  build_stage instrument env CARGO_ENCODED_RUSTFLAGS="$BASE_FLAGS"$'\x1f'"-Cinstrument-coverage" \
    cargo +1.88 build --release -p turso_cli --locked
  copy_binary "$OUT/instrument"
}

train() {
  disk_guard
  rm -f "$OUT"/train/*.profraw
  local t21=/home/arch/turso-work/wt/t21-observability/fork-work/bench/t21/run_t21.py
  local t0=$SECONDS
  TURSODB="$OUT/instrument/tursodb" LLVM_PROFILE_FILE="$OUT/train/train-%p-%m.profraw" \
    python3 "$t21" --engine turso --scale 100000 --seed 1729 --reps 1 \
      --variants A,C,D --workdir "$OUT/train-work" \
      --out "$RAW/train-t21-seed1729.jsonl" > "$RAW/train-run.log" 2>&1 \
    || { echo "training run failed; see $RAW/train-run.log" >&2; tail -20 "$RAW/train-run.log" >&2; exit 1; }
  local n
  n=$(ls "$OUT"/train/*.profraw 2>/dev/null | wc -l)
  echo "training profraw files: $n (wall $((SECONDS-t0))s)"
  if [ "$n" -lt 1 ]; then echo "no profraw produced" >&2; exit 1; fi
  "$PROFDATA" merge -o "$OUT/merged.profdata" "$OUT"/train/*.profraw
  "$PROFDATA" show "$OUT/merged.profdata" > "$RAW/profdata-summary.txt" 2>&1 || true
  head -5 "$RAW/profdata-summary.txt" || true
}

use() {
  build_stage use env CARGO_ENCODED_RUSTFLAGS="$BASE_FLAGS"$'\x1f'"-Cprofile-use=$OUT/merged.profdata" \
    cargo +1.88 build --release -p turso_cli --locked
  copy_binary "$OUT/pgo"
}

eval() {
  disk_guard
  local t21=/home/arch/turso-work/wt/t21-observability/fork-work/bench/t21/run_t21.py
  for arm in release pgo; do
    echo "=== eval $arm (held-out seed 3737) ==="
    local t0=$SECONDS
    TURSODB="$OUT/$arm/tursodb" MIMALLOC_PURGE_DELAY=-1 \
      python3 "$t21" --engine turso --scale 100000 --seed 3737 --reps 3 \
        --variants A,C,D --workdir "$OUT/eval-$arm" \
        --out "$RAW/eval-$arm-seed3737.jsonl" > "$RAW/eval-$arm.log" 2>&1 \
      || { echo "eval $arm failed; see $RAW/eval-$arm.log" >&2; tail -20 "$RAW/eval-$arm.log" >&2; exit 1; }
    echo "eval $arm ok in $((SECONDS-t0))s"
  done
}

case "${1:-all}" in
  baseline) baseline ;;
  instrument) instrument ;;
  train) train ;;
  use) use ;;
  eval) eval ;;
  all) baseline; instrument; train; use; eval ;;
  *) echo "usage: $0 [baseline|instrument|train|use|eval|all]" >&2; exit 2 ;;
esac
