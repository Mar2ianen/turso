#!/usr/bin/env python3
"""Downstream benchmark runner (T23).

Runs the same workload command under several engine variants in
round-robin order (A B A B ...) so slow drift/noise does not map onto
one variant, and records per-run wall time, child peak RSS (wait4
rusage), exit code, stdout/stderr, and hashes/sizes of declared
output files. A JSON spec describes the variants; see README.md.

Resource guard: refuses to start a phase when free disk < 20 GiB.
"""

import argparse
import hashlib
import json
import os
import statistics
import subprocess
import sys
import time

MIN_FREE_BYTES = 20 * 1024**3


def free_bytes(path="/"):
    st = os.statvfs(path)
    return st.f_bavail * st.f_frsize


def check_disk(context, paths=("/",)):
    # Check every relevant filesystem: builds may target a tmpfs
    # workdir whose free space differs from the root disk.
    worst = None
    for path in paths:
        try:
            free = free_bytes(path)
        except OSError:
            continue
        if worst is None or free < worst[1]:
            worst = (path, free)
        if free < MIN_FREE_BYTES:
            raise SystemExit(
                f"disk guard: {free / 2**30:.1f} GiB free on {path} < 20 GiB "
                f"before {context}; aborting"
            )
    return worst[1] if worst else free_bytes()


def sha256_and_size(path):
    h = hashlib.sha256()
    size = 0
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            size += len(chunk)
            h.update(chunk)
    return h.hexdigest(), size


def run_child(argv, cwd, env, stdout_path, stderr_path):
    """Run argv via fork/exec so wait4 rusage gives this child's peak RSS."""
    start = time.monotonic()
    pid = os.fork()
    if pid == 0:
        try:
            if cwd:
                os.chdir(cwd)
            with open(stdout_path, "wb") as out, open(stderr_path, "wb") as err:
                os.dup2(out.fileno(), 1)
                os.dup2(err.fileno(), 2)
            os.execvpe(argv[0], argv, env)
        except BaseException:
            os._exit(127)
    _, status, rusage = os.wait4(pid, 0)
    wall = time.monotonic() - start
    if os.WIFEXITED(status):
        code = os.WEXITSTATUS(status)
    elif os.WIFSIGNALED(status):
        code = 128 + os.WTERMSIG(status)
    else:
        code = -1
    # ru_maxrss is KiB on Linux.
    return {
        "exit_code": code,
        "wall_s": wall,
        "child_maxrss_kib": int(rusage.ru_maxrss),
        "user_s": rusage.ru_utime,
        "sys_s": rusage.ru_stime,
    }


def git_rev(path):
    try:
        out = subprocess.run(
            ["git", "-C", path, "rev-parse", "HEAD"],
            capture_output=True, text=True, timeout=30,
        )
        return out.stdout.strip() if out.returncode == 0 else None
    except Exception:
        return None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--spec", required=True, help="JSON spec file")
    ap.add_argument("--out", required=True, help="output JSON results path")
    ap.add_argument("--repeats", type=int, default=5)
    ap.add_argument("--skip-builds", action="store_true")
    args = ap.parse_args()

    with open(args.spec) as f:
        spec = json.load(f)
    variants = spec["variants"]
    workdir = os.path.abspath(spec.get("workdir", "."))
    os.makedirs(workdir, exist_ok=True)

    provenance = {
        "spec": spec.get("name"),
        "host": {
            "uname": os.uname().sysname + " " + os.uname().machine,
            "cpu": next(
                (ln.split(":", 1)[1].strip() for ln in open("/proc/cpuinfo")
                 if ln.startswith("model name")),
                "unknown",
            ),
            "nproc": os.cpu_count(),
        },
        "repeats": args.repeats,
        "variants": [
            {
                "name": v["name"],
                "cwd": v.get("cwd"),
                "turso_dir": v.get("turso_dir"),
                "turso_rev": git_rev(v["turso_dir"]) if v.get("turso_dir") else None,
                "app_rev": git_rev(v.get("cwd")) if v.get("cwd") else None,
            }
            for v in variants
        ],
    }

    base_env = dict(os.environ)
    runs = []

    if not args.skip_builds:
        for v in variants:
            if not v.get("build"):
                continue
            check_disk(f"build {v['name']}", ("/", workdir))
            tag = f"build-{v['name']}"
            env = dict(base_env)
            env.update({k: str(val) for k, val in v.get("env", {}).items()})
            res = run_child(
                v["build"], v.get("cwd"), env,
                os.path.join(workdir, tag + ".stdout.log"),
                os.path.join(workdir, tag + ".stderr.log"),
            )
            res.update({"phase": "build", "variant": v["name"]})
            runs.append(res)
            print(f"[build] {v['name']}: exit={res['exit_code']} wall={res['wall_s']:.2f}s", flush=True)
            if res["exit_code"] != 0:
                print(f"build failed for {v['name']}; see {workdir}/{tag}.stderr.log", file=sys.stderr)
                # Continue: record failure, benchmark runs will likely fail too.

    for rep in range(args.repeats):
        for v in variants:
            check_disk(f"bench {v['name']} rep {rep}", ("/", workdir))
            tag = f"{v['name']}-rep{rep}"
            env = dict(base_env)
            env.update({k: str(val) for k, val in v.get("env", {}).items()})
            argv = [str(a) for a in v["run"]]
            # Per-repeat output placeholders: {rep} in args and env values.
            argv = [a.replace("{rep}", str(rep)) for a in argv]
            env = {k: val.replace("{rep}", str(rep)) for k, val in env.items()}
            res = run_child(
                argv, v.get("cwd"), env,
                os.path.join(workdir, tag + ".stdout.log"),
                os.path.join(workdir, tag + ".stderr.log"),
            )
            outputs = {}
            for rel in v.get("outputs", []):
                rel_r = rel.replace("{rep}", str(rep))
                path = rel_r if os.path.isabs(rel_r) else os.path.join(v.get("cwd") or ".", rel_r)
                if os.path.isfile(path):
                    digest, size = sha256_and_size(path)
                    outputs[rel_r] = {"sha256": digest, "bytes": size}
                else:
                    outputs[rel_r] = {"missing": True}
            res.update({"phase": "bench", "variant": v["name"], "repeat": rep, "outputs": outputs})
            runs.append(res)
            print(
                f"[bench] {v['name']} rep{rep}: exit={res['exit_code']} "
                f"wall={res['wall_s']:.3f}s rss={res['child_maxrss_kib'] / 1024:.1f}MiB",
                flush=True,
            )

    summary = {}
    for v in variants:
        bench = [r for r in runs if r["phase"] == "bench" and r["variant"] == v["name"] and r["exit_code"] == 0]
        if bench:
            walls = [r["wall_s"] for r in bench]
            summary[v["name"]] = {
                "ok_repeats": len(bench),
                "wall_median_s": statistics.median(walls),
                "wall_min_s": min(walls),
                "wall_max_s": max(walls),
                "child_maxrss_mib_max": max(r["child_maxrss_kib"] for r in bench) / 1024,
            }

    result = {"provenance": provenance, "runs": runs, "summary": summary}
    with open(args.out, "w") as f:
        json.dump(result, f, indent=2)
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
