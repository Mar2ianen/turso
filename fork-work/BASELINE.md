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

## Objective amendments

Formal amendments to the four-slice objective, each with
executed evidence (missing evidence is not a result; gates
are not weakened silently — amendments are explicit). The
acceptance status of the objective as amended is recorded
in `AUDIT-QUEUE.md` § "Four-slice objective — acceptance
status (amended 2026-12-15)"; the tier item below is the
second amendment:

- **2026-12-15 — Slice 2 (Archmage on pinned MSRV 1.88):
  closed by waiver, owner decision.** The objective's
  "Archmage conformance on pinned 1.88" is amended to
  "Archmage conformance verified on rustc 1.95; MSRV-1.88
  build waived". Evidence: executed version sweep
  (`reports/raw/T07/archmage-msrv188-waiver.log`) — every
  published archmage/magetypes release 0.3.0–0.9.33 declares
  `rust-version = "1.89"` upstream; no 1.88-compatible pin
  exists; `cargo check -F simd-lib` on 1.88 fails at resolve.
  Backend conformance on 1.95: turboquant suite 21/21 PASS
  (`reports/raw/T07/archmage-msrv-simd195.log`). Production
  path (`turso_vector_simd`) conformance on the 1.88 pin is
  complete as originally specified (AVX2 native / NEON QEMU /
  WASM Node / ASan / Miri / Kani / 10M fuzz / exhaustive
  maddubs — see T07 report). Owner explicitly chose
  "keep waiver" over bumping the workspace pin to ≥1.89
  (2026-12-15). Revisit only if upstream lowers MSRV or the
  pin is independently bumped. Toolchain pin above unchanged
  (`rust-toolchain.toml` = 1.88).

- **2026-12-15 — Slice 1 (tier production enablement):
  closed as opt-in, owner decision.** Enable-by-default
  criterion (1) (cold equal-RAM win) measured NOT met
  (hits=2/2425 = 0.08%, latency parity/order-dependent;
  `reports/raw/T24/tier-cold-hitrate*.log`); criterion (2)
  (SQL hit-rate instrumentation) met via
  `PRAGMA compressed_tier_stats`. Owner chose continued
  env-gated opt-in over default-on. Revisit only with
  locality-heavy evidence or a far larger
  budget-to-working-set ratio.
