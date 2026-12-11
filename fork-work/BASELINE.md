# Pinned baseline (T00)

Recorded 2026-12-11 (first T00 pass). Do not move these pins silently;
re-pinning is a separate commit with a reason.

| Item | Value |
|---|---|
| Fork | https://github.com/Mar2ianen/turso |
| Fork `main` SHA (baseline base) | `0a340583eabbfeaea1f64c63290f85ec62b64173` (2026-12-05) |
| Upstream `main` SHA at pin time | `ee3c805b1f4a922b2e31f07a0aa0bffc47cfd9ed` (2026-12-12 +0900 commit date; 2026-12-11 local) |
| Fork vs upstream | fork is 689 behind, 0 ahead (`rev-list --left-right --count upstream/main...origin/main` = `689 0`) |
| T00 integration branch | `t00-baseline` (from fork `main` above) |
| Rust toolchain | `1.88.0` (`rust-toolchain.toml` in repo; `rustc +1.88`) |
| Default (non-repo) rustc on this machine | 1.95.0 — not used inside the repo |
| CPU | AMD Ryzen 5 5600X, 6 cores / 12 threads, AVX2+FMA, **no AVX-512** |
| RAM | 15 GiB total |
| Disk | 457G total, 68G free at pin time (85% used) — monitor before builds |
| OS/kernel | Arch Linux, `7.3.5-zen1-1-zen x86_64` |

Resource budget for this machine (all tasks):

- Shared cargo target: `~/turso-work/.shared-target` (one target dir for
  all worktrees; do not create per-worktree `target/` dirs).
- `CARGO_BUILD_JOBS=4` max to bound RAM on this 12-thread machine.
- Check `df -h /` before each build; stop and report if free space < 20G.
- Never delete active worktrees or another agent's worktree.

Baseline checks are run and recorded in `reports/T00-baseline.md`.
