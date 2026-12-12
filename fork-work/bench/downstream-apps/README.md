# Downstream-app benchmarks (T23)

Goal: measure the fork's applied performance inside **real
open-source applications that embed Turso**, not only synthetic
microbenchmarks. The only changed variable between arms is the Turso
engine implementation behind the application's dependency.

## Arms

| Arm | Engine |
|---|---|
| `app-pinned` | the exact Turso version the app pins today (crates.io / PyPI / its own fork rev) |
| `upstream-pin` | upstream Turso at the fork baseline pin `0a340583eabbfeaea1f64c63290f85ec62b64173` |
| `fork-integration` | this fork's `integration` branch (all T-task optimizations together) |
| `sqlite` (where the app supports it) | SQLite via the app's own alternative backend, for reference |

Comparing `upstream-pin` vs `fork-integration` isolates fork changes
from upstream improvements shipped after the pin. Comparing against
`app-pinned` shows the user-visible delta today.

## Method

- Same application commit, same compiler/interpreter, same feature
  flags, same seeded inputs across arms; only the Turso dependency
  source changes (Cargo `[patch]` / git rev / locally built wheel).
- `run_bench.py` executes arms **round-robin** (A B A B ...) for
  `--repeats` repetitions, records per-run wall time, child peak RSS
  (`wait4` rusage), exit codes, and SHA-256/size of declared output
  files (result equivalence is checked by hash, not eyeballed).
- Builds run once per arm (`build` commands in the spec); benchmark
  commands repeat. Raw stdout/stderr per run are kept next to the
  results JSON; summaries go into `fork-work/reports/raw/T23/`.
- Resource guards: the runner refuses a phase when free disk is
  below 20 GiB; builds use `CARGO_BUILD_JOBS=4`. External app clones
  and their target dirs live outside the repo (under
  `/tmp/opencode/downstream-apps/`) and are never committed.
- Fully fixed inputs: embedding corpora, document sets, and query
  workloads are generated with pinned seeds and hashed; any network
  or LLM inference is excluded from timed sections (embeddings are
  precomputed fixtures).

## Spec format

```json
{
  "name": "toasty-oltp",
  "workdir": "/tmp/opencode/downstream-apps/results/toasty",
  "variants": [
    {
      "name": "upstream-pin",
      "cwd": "/tmp/opencode/downstream-apps/toasty-upstream",
      "turso_dir": "/home/arch/turso-work/turso",
      "env": {"CARGO_BUILD_JOBS": "4"},
      "build": ["cargo", "+1.88", "build", "--release", "-p", "example"],
      "run": ["./target/release/example", "--workload", "oltp", "--seed", "42"],
      "outputs": ["result.json"]
    }
  ]
}
```

## Candidates

| App | Load class | Priority | Status notes |
|---|---|---|---|
| Cognee (topoteretes/cognee) | RAG, vectors, graph, embedding cache | very high | audit in progress |
| Readest (readest/readest) | FTS library search, WASM, mobile RAM | very high | audit in progress |
| Toasty (tokio-rs/toasty) | ORM OLTP, SQL correctness | high | audit in progress |
| Spice.ai (spiceai/spiceai) | metastore MVCC/CDC/ingest | high | audit in progress |
| Probe (probelabs/probe) | source-code indexing/search | medium | audit in progress |
| Burn (tracel-ai/burn) | ML backend integration | investigate | audit in progress |
| Cheers (yah-ai/cheers) | server storage backend | investigate | audit in progress |

Per-app specs, exact dependency-swap patches, commands, and findings
land in this directory and in `fork-work/reports/T23-downstream-apps.md`.
