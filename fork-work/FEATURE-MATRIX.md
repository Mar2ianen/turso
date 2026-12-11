# Feature / CI matrix (T00)

Fork push reality: existing workflows trigger mostly on push to `main`
and PRs. Pushing a task branch alone runs ~nothing; a PR to fork `main`
would trigger the full matrix. No new workflow is authored in T00.

| CI (`.github/workflows/`) | What it does | Local equivalent | T00 status |
|---|---|---|---|
| `rust.yml` fmt | `cargo fmt --check` (+fuzz) | same | PASS |
| `rust.yml` deny | `cargo deny check licenses` | needs cargo-deny (absent) | not run |
| `rust.yml` build | `cargo build --locked --all-features` | `cargo check --workspace --exclude memory-benchmark --locked` | PASS (check, not full build) |
| `rust.yml` nextest | workspace nextest (llvm-cov) | `cargo test -p <pkg>` subsets (nextest absent) | subset PASS (see T00 report) |
| `rust.yml` clippy+lint | clippy workspace + `scripts/lint/run.sh` | per-task clippy on touched packages | not run in T00 |
| `rust.yml` simulator | `limbo_sim` matrix, fixed seeds | `cargo run -p limbo_sim --profile simulator --seed 1 ...` | deferred to code-changing tasks |
| `rust.yml` diff-fuzzer | 7 profiles x seeds, `-n 1000` | `scripts/diff.sh` smoke + fuzzer single seed | smoke PASS x2 |
| `rust.yml` whopper/shuttle/loon | concurrent simulator, shuttle | `testing/concurrent-simulator/bin/run` | deferred |
| `sqltest.yml` | conformance corpora (cli/rust/js, MVCC, PG) | `make -C sqlite/conformance check/run-rust` | deferred (builds runner; run per-task) |
| `fuzz.yml` | libFuzzer targets (nightly) | needs nightly + cargo-fuzz | not available locally |
| `codspeed.yml` | benches on runners | `cargo check -p turso_benches --benches` (compile only) | PASS compile; no measured runs in T00 |
| publish/release/bindings | tags, crates, npm, java/go/python | n/a for fork task branches | n/a |

Differential harness entry points (existing, reused):

- `scripts/diff.sh "SQL"` — sqlite3 vs tursodb; exits 0 even on FAIL, parse stdout.
- `testing/differential-oracle/fuzzer` (`differential_fuzzer`, profiles, `--seed`, `-n`).
- `testing/simulator` (`limbo_sim`), `testing/concurrent-simulator` (`turso_whopper`), `testing/stress`.

Benchmark entry points (existing): `benches/` (`turso_benches`, CodSpeed/divan
macros per repo AGENTS.md), `perf/` packages (throughput, latency, fts, memory).
Full measured runs belong to the task that changes the measured code.
