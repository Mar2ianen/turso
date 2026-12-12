# Instantiating the T23 downstream arms (exact reproduction)

External sources live outside the repo. Per-arm cargo target dirs are
mandatory (a shared target collides on the unhashed
`libturso_sdk_kit.rlib` across different `turso_core` sources).
Host toolchain for Rust downstream builds: default `cargo` (1.95.0);
all arms identical. `CARGO_BUILD_JOBS=4` throughout.

## Toasty (tokio-rs/toasty @ 0e1ac9d9)

```bash
git clone --depth 1 https://github.com/tokio-rs/toasty /tmp/opencode/downstream-apps/toasty
cp -a .../toasty .../toasty-upstream; cp -a .../toasty .../toasty-fork
# in toasty-upstream/Cargo.toml and toasty-fork/Cargo.toml replace:
#   turso = { version = "0.8", default-features = false }
# with path deps on <turso-src>/bindings/rust (main clone for upstream-pin,
# wt/integration for fork). app-pinned copy stays unchanged (crates.io 0.8.4).
# workload: copy workload-src/toasty to workloads/<arm>, sed ARM_TOASTY_PATH ->
# arm clone path; ARM_TURSO_PATH -> turso src (app-pinned: replace turso dep line
# with version = "0.8").
CARGO_TARGET_DIR=~/.downstream-targets/toasty-<arm> cargo build --release \
  --manifest-path workloads/<arm>/Cargo.toml
cp <target>/release/t23-toasty-workload bin/toasty-<arm>
# driver suite gate (per arm):
CARGO_TARGET_DIR=~/.downstream-targets/toasty-<arm> cargo test --release \
  --manifest-path <arm-clone>/Cargo.toml -p tests --features turso --test turso
```

## Burn (tracel-ai/burn @ f58056e8)

Clone `--depth 1 --filter=blob:none`; patch root
`turso = { version = "0.8.2", default-features = false }` to path deps
per arm. Workload from `workload-src/burn` (sed `ARM_BURN_PATH`).
Gate: `cargo test --release -p burn-dataset --features sqlite --lib`
in the arm clone (fork: 69 passed).

## Readest shapes (readest/tauri-plugin-turso @ 1b974a3a)

Workload from `workload-src/readest` (sed `ARM_TURSO_PATH`; app-pinned
uses `version = "0.8.4"`). Plugin gate (fork arm): copy plugin repo,
patch `turso = { version = "0.8.4", ... }` to the integration
`bindings/rust` path, `cargo test` in the copy (1 passed).

## Cognee (topoteretes/cognee v1.6.3 @ 0a2853d3)

```bash
# wheels (lib-release profile, repo-pinned rustc 1.88 via rust-toolchain.toml):
CARGO_TARGET_DIR=~/.downstream-targets/wheel-<arm> maturin build \
  --manifest-path <turso-src>/bindings/python/Cargo.toml \
  --profile lib-release --out ~/.downstream/wheels/<arm>
# stage-0 venvs: uv venv --python 3.11 (uv python install 3.11 first);
# uv pip install --python <venv> pyturso==0.7.2| <wheel> sqlalchemy numpy
# stage-1: uv sync --extra turso --extra dev --python 3.11 in the cognee
# checkout with UV_PROJECT_ENVIRONMENT=<venv>; then per arm:
#   uv pip install --python <venv> --force-reinstall --no-deps <wheel-or-pypi>
# and run the CI adapter-test file list with the venv python directly
# (never `uv run` after a wheel swap: it re-syncs to the lockfile).
# Source arms need --runxfail (the 0.7.2 join-bug test is strict-xfail and
# the bug is fixed at the pin). Record per run: turso_version(),
# turso .so sha256, TURSO_JOURNAL_MODE (see cognee-suite-*-v2.log headers).
```

## Cheers (yah-ai/cheers @ 42258ee) — correctness gate, fork arm

Clone cheers + sibling `yah-ai/mshr` at `../mshr` (path dep). In the
benchmark copy only: root `turso` dep → integration `bindings/rust`
path; `mshr` version req `0.9.0` → `0.8.51` (published main; the
0.9.0 line is monorepo-only). `cargo +1.95 test -p cheers-turso`:
26 unit + 5 flip (sqlx↔turso format both directions) + 3 magic-link
+ 31 store suite + 1 doctest, all PASS (`test-cheers-fork4.log`).
