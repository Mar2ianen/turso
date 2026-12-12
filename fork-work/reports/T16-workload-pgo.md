# T16 — Workload PGO: compiler-PGO experiment BLOCKED on instrumented-binary crash

Status: REVIEW (compiler-PGO sub-slice completed via -Cinstrument-coverage route with a NEGATIVE held-out result; the T16 goal's in-engine profiler remains unimplemented — see below).

Branch: `t16-pgo` (`306336743c`) on `integration` `8643744a0c`. Worktree `wt/t16-pgo`. Harness: `fork-work/bench/t16/run_pgo.sh` (on the branch). Goal `goals/T16-workload-pgo.md`.

## What was attempted

Canonical Rust PGO flow for `tursodb` (release profile), identical flags per stage via `CARGO_ENCODED_RUSTFLAGS` (replicating `.cargo/config.toml` linux-gnu flags):

1. `baseline`: `cargo +1.88 build --release -p turso_cli --locked` — **OK** (130 s, binary 135,732,480 B, sha256 in `reports/raw/T16/build-baseline.log` on the branch).
2. `instrument`: same + `-Cprofile-generate=<dir>` — **OK** (180 s).
3. `train`: T21 seed 1729 @100k variants A/C/D through the instrumented binary — runs complete, 3 profraw files produced, **but `llvm-profdata merge` fails: "no profile can be merged"** (files truncated / too much profile data).

## Diagnosis (evidence in `reports/raw/T16/` on branch + session logs)

- The instrumented binary exits 139 (SIGSEGV) **during profile flush at exit**, after producing correct query output — even for `SELECT 1` on `:memory:`.
- Gdb backtrace: crash in compiler-rt `lprofWriteDataImpl` (`InstrProfilingWriter.c:357`) called from `__llvm_profile_write_file` via `exit()` (CLI `handle_first_input` → `std::process::exit`).
- Reproduced identically with: rustc 1.88 and 1.95; thin-LTO (release default) and `-Clto=no`; with and without `-Wl,-z,nodelete`; with and without mimalloc (default CLI feature). Not a toolchain-version-specific or allocator-specific fault by these axes.
- `llvm-tools-preview` for 1.88 installed (sysroot `llvm-profdata` = LLVM 20.1.5-rust-1.88) — version pairing is correct, yet profraw is truncated mid-write consistent with the crash.

## State

Use-stage (profile-use build) and held-out eval (T21 seed 3737) never ran. No profile data was merged, no PGO binary exists, and **no performance claim is made**. Disk guard respected throughout (lowest ~30 GiB free during diagnosis; downstream target dirs pruned afterwards).


## Resolution via instrument-coverage (completed loop, negative result)

The `-Cprofile-generate` crash was bypassed by training with
`-Cinstrument-coverage` instead (same LLVM profdata format; the
use-stage builds with `-Cprofile-use` and produced **zero**
profile-mismatch warnings). Full loop on integration `ff8a354137`
prior state (builds in `reports/raw/T16/build-*.log`):

- baseline release ingest (T21, 100k rows): 2.51–3.11 s across variants/seeds
- instrument-coverage training (seed 1729, A/C/D @100k): completes; merged profdata: 90,881 functions
- profile-use build: OK, binary +2.1% size (138,750,592 vs 135,946,032 B)
- held-out eval (seed 3737 reps=3, seed 9999 reps=1 ×2 interleaved, variants A/C/D): **PGO ingest 3.81–4.71 s vs release 2.46–3.11 s — consistently ~40% slower on every variant/round**; query times unchanged within measurement quantization; peak RSS equal (~82 MiB).

Verdict per the pre-registered threshold (≥3% held-out gain required): **negative result — do not adopt compiler PGO for this binary profile**. No repo profile changes were committed. The `run_pgo.sh` script on branch `t16-pgo` now defaults to the instrument-coverage route with the crash documented.
## Next steps (when revisited)

1. Reduce: does a minimal `turso_core`-only binary (no CLI) flush cleanly? Does `std::process::exit` vs returning from `main` matter (atexit ordering with the CLI's exit path)?
2. Try `-Cprofile-generate` with `LLVM_PROFILE_MERGE`? / per-module `-Cinstrument-coverage` off; check compiler-rt known issues for very large counter sections (~10 MB profraw).
3. Consider BOLT or sampling-based alternatives only after the flush crash is understood; do not merge profdata across mismatched stages.

Note: the T16 goal acceptance (observe-only in-engine profiler → opt-in, cold/learned replay) remains entirely unimplemented; compiler PGO was only ever a candidate sub-slice.
