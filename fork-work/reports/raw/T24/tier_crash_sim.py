import subprocess, signal, time, os, shutil, sys

BIN = "/srv/storage/research/cargo-target/release/tursodb"
WORK = "/srv/storage/research/work/tier-crash-sim"

def row_text(i):
    return ("row-%04d-" % i) + ("lorem ipsum dolor sit amet " * (i % 7))

def setup_sql():
    parts = ["CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT, n REAL);"]
    for i in range(1, 3001):
        parts.append(f"INSERT INTO t VALUES ({i}, '{row_text(i)}', {i * 0.5:.2f});")
    return "\n".join(parts) + "\n"

def chunk_sql(chunk_id):
    # One atomic chunk: BEGIN + 10 inserts + COMMIT.
    base = 9000 + chunk_id * 100
    lines = ["BEGIN;"]
    for k in range(10):
        i = base + k
        lines.append(f"INSERT INTO t VALUES ({i}, '{row_text(i)}', {i * 0.5:.2f});")
    lines.append("COMMIT;")
    return lines

def mixed_sql():
    lines = []
    for i in range(1, 3001, 10):
        lines.append(f"UPDATE t SET v = v || ' u' WHERE id = {i};")
    for c in range(40):
        lines += chunk_sql(c)
        lines.append(f"SELECT count(*) FROM t WHERE id >= {9000 + c * 100};")
        lines.append(f"DELETE FROM t WHERE id = {9000 + c * 100 + 5};")
    return lines

def run_batch(db, sql, env, timeout=900):
    p = subprocess.run([BIN, db], input=sql, capture_output=True, text=True, env=env, timeout=timeout)
    return p.stdout, p.stderr, p.returncode

def numbers(out):
    res = []
    for ln in out.splitlines():
        ln = ln.strip().strip("│").strip()
        if ln.lstrip("-").isdigit():
            res.append(int(ln))
    return res

def disk_bytes(d):
    total = 0
    for name in os.listdir(d):
        total += os.path.getsize(os.path.join(d, name))
    return total

def scenario(mode, kill):
    # mode: "off" (hot-only 160 pages = 640KiB) vs "on" (hot 32 pages + tier total 640KiB)
    d = os.path.join(WORK, mode)
    shutil.rmtree(d, ignore_errors=True)
    os.makedirs(d)
    db = os.path.join(d, "crash.db")
    env = dict(os.environ)
    if mode == "on":
        env["TURSO_COMPRESSED_CACHE_TOTAL"] = "655360"
        cache_pages = 32
    else:
        env.pop("TURSO_COMPRESSED_CACHE_TOTAL", None)
        cache_pages = 160
    # Setup with cache preset via first pragma in the same session as workload phases.
    out, err, rc = run_batch(db, f"PRAGMA cache_size={cache_pages};\n" + setup_sql(), env)
    assert rc == 0, err[-1000:]
    t0 = time.perf_counter()
    if kill:
        proc = subprocess.Popen([BIN, db], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, text=True, env=env)
        proc.stdin.write(f"PRAGMA cache_size={cache_pages};\n")
        proc.stdin.flush()
        lines = mixed_sql()
        sent = 0
        start = time.time()
        for ln in lines:
            proc.stdin.write(ln + "\n")
            sent += 1
            if sent % 20 == 0:
                proc.stdin.flush()
                time.sleep(0.02)
            if sent % 200 == 0 and time.time() - start > 1.5:
                break
        proc.stdin.flush()
        time.sleep(0.3)
        proc.send_signal(signal.SIGKILL)
        proc.wait(timeout=60)
        wall = time.perf_counter() - t0
        print(f"[{mode}] killed after ~{sent} mixed statements, rc={proc.returncode}, wall={wall:.2f}s")
    else:
        out, err, rc = run_batch(db, f"PRAGMA cache_size={cache_pages};\n" + "\n".join(mixed_sql()) + "\n", env)
        wall = time.perf_counter() - t0
        assert rc == 0, err[-1000:]
        print(f"[{mode}] completed mixed workload rc=0 wall={wall:.2f}s")
    # Reopen + verify invariants.
    verify = [
        "PRAGMA integrity_check;",
        "SELECT count(*) FROM t;",
        "SELECT count(*) FROM t WHERE id BETWEEN 1 AND 3000;",
        "SELECT sum(id) FROM t WHERE id BETWEEN 1 AND 3000;",
    ]
    out, err, rc = run_batch(db, "\n".join(verify) + "\n", env)
    nums = numbers(out)
    integrity_ok = "│ ok" in out
    print(f"[{mode}] reopen integrity_ok={integrity_ok} nums={nums} disk_bytes={disk_bytes(d)}")
    # Row-pattern invariant: every base row text matches deterministic pattern (+ optional ' u').
    probe_sql = "SELECT count(*) FROM t WHERE id BETWEEN 1 AND 3000 AND v NOT LIKE 'row-%';\n"
    out2, _, _ = run_batch(db, probe_sql, env)
    bad = numbers(out2)
    print(f"[{mode}] pattern violations={bad}")
    # Chunk atomicity: for each chunk, present count is 0 or 9 (10 inserted -1 deleted post-commit) or 10 if delete not yet executed pre-kill; never partial 1..8 except the in-flight chunk at kill moment may be 0 (uncommitted) — partial counts 1-9 with delete missing indicate torn chunk.
    chunk_sql_q = []
    for c in range(40):
        b = 9000 + c * 100
        chunk_sql_q.append(f"SELECT count(*) FROM t WHERE id BETWEEN {b} AND {b+9};")
    out3, _, _ = run_batch(db, "\n".join(chunk_sql_q) + "\n", env)
    counts = numbers(out3)
    partial = [c for c in counts if 0 < c < 9]
    print(f"[{mode}] chunk counts (first 10)={counts[:10]} partial_chunks={len(partial)}")
    ok = integrity_ok and rc == 0 and bad == [0] and len(partial) == 0 and nums[1] == 3000
    print(f"[{mode}] invariants:", "PASS" if ok else "FAIL")
    return ok, wall, disk_bytes(d), out

shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK)
results = {}
for mode in ("off", "on"):
    ok, wall, disk, _ = scenario(mode, kill=False)
    results[mode] = (ok, wall, disk)
print(f"complete-run wall off={results['off'][1]:.2f}s on={results['on'][1]:.2f}s disk off={results['off'][2]} on={results['on'][2]}")
all_ok = all(v[0] for v in results.values())
for mode in ("off", "on"):
    ok, wall, disk, _ = scenario(mode, kill=True)
    results[mode + "-kill"] = (ok, wall, disk)
    all_ok = all_ok and ok
print("CRASHSIM:", "PASS" if all_ok else "FAIL")
sys.exit(0 if all_ok else 1)
