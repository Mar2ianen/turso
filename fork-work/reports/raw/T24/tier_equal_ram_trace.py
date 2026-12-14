"""Equal-total-RAM SQL trace: compressed tier ON vs OFF.

ON : TURSO_COMPRESSED_CACHE_TOTAL=524288 (soft total bytes,
     HOT+tier charged together; see set_compressed_cache_total_budget)
OFF: PRAGMA cache_size=-512 (512 KiB plain page cache)
Both modes also set cache_size=-512 in-session so the hot
soft limit is identical; the tier's total accounting then
bounds HOT+WARM+COLD to the same 512 KiB. Soft limits are
not hard RSS caps (documented in the tier module); peak RSS
is measured separately via /usr/bin/time -v.

Per-query latency comes from the CLI `--timer`-style stats
(`total:` line per input line). Physical read bytes are
polled from /proc/<pid>/io during the measured run.
"""
import subprocess, os, shutil, sys, re, time, threading, statistics

BIN = "/srv/storage/research/work/simd-conf/tursodb-tier-on"
WORK = "/srv/storage/research/work/tier-equal-ram"
TOTAL = 524288

def setup_sql():
    parts = ["BEGIN;",
             "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT, n REAL);",
             "CREATE INDEX ti ON t(n);"]
    for i in range(1, 20001):
        txt = ("row-%05d-" % i) + ("lorem ipsum dolor sit amet " * (i % 7))
        parts.append(f"INSERT INTO t VALUES ({i}, '{txt}', {i * 0.5:.2f});")
    parts.append("COMMIT;")
    return "\n".join(parts) + "\n"

def measured_lines():
    lines = [".timer on", "PRAGMA cache_size=-512;"]
    state = 12345
    def rnd(n):
        nonlocal state
        state = (state * 6364136223846793005 + 1442695040888963407) % (1 << 64)
        return (state >> 33) % n
    for k in range(3000):
        i = 1 + rnd(20000)
        lines.append(f"SELECT id, substr(v,1,40) FROM t WHERE id={i};")
        if k % 10 == 9:
            lines.append(f"UPDATE t SET n=n+0.25 WHERE id={i};")
        if k % 50 == 49:
            a = 1 + rnd(15000)
            lines.append(f"SELECT count(*), sum(n) FROM t WHERE id BETWEEN {a} AND {a+4999};")
    return lines

def poll_read_bytes(pid, stop, out):
    last = 0
    peak_total = 0
    while not stop.is_set():
        try:
            with open(f"/proc/{pid}/io") as f:
                for ln in f:
                    if ln.startswith("read_bytes:"):
                        v = int(ln.split()[1])
                        peak_total = v
        except FileNotFoundError:
            break
        time.sleep(0.02)
    out.append(peak_total)

def parse_totals(text):
    vals = []
    for m in re.finditer(r"total: ([\d.]+) (us|ms|s)\b", text):
        v, unit = float(m.group(1)), m.group(2)
        vals.append(v * (1e-3 if unit == "us" else 1.0 if unit == "ms" else 1000.0))
    return vals  # milliseconds

def strip_stats(text):
    return "\n".join(ln for ln in text.splitlines()
                     if not ln.startswith(("Command stats:", "query execution stats:",
                                            "total:", "Execution:", "I/O:", "---")))

def pct(vals, q):
    s = sorted(vals)
    return s[min(len(s) - 1, int(q * len(s)))]

def run_phase(tag, on, lines):
    d = os.path.join(WORK, tag)
    db = os.path.join(d, "trace.db")
    env = dict(os.environ)
    env.pop("TURSO_COMPRESSED_CACHE_TOTAL", None)
    if on:
        env["TURSO_COMPRESSED_CACHE_TOTAL"] = str(TOTAL)
    # setup (identical bytes both modes)
    p = subprocess.run([BIN, db], input=setup_sql(), capture_output=True, text=True, env=env, timeout=900)
    assert p.returncode == 0, p.stderr[-2000:]
    setup_bytes = os.path.getsize(db)
    # measured
    stop = threading.Event()
    reads = []
    proc = subprocess.Popen([BIN, db], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, text=True, env=env)
    t = threading.Thread(target=poll_read_bytes, args=(proc.pid, stop, reads), daemon=True)
    t.start()
    out, _ = proc.communicate("\n".join(lines) + "\n", timeout=1200)
    stop.set(); t.join(timeout=2)
    vals = parse_totals(out)
    # first two totals are .timer + PRAGMA lines
    body = vals[2:]
    res = {
        "n": len(body),
        "p50": pct(body, 0.50), "p95": pct(body, 0.95), "p99": pct(body, 0.99),
        "max": max(body), "mean": statistics.mean(body),
        "read_bytes": reads[0] if reads else -1,
        "setup_bytes": setup_bytes,
        "db_bytes_after": os.path.getsize(db),
        "clean": strip_stats(out),
    }
    print(f"{tag}: n={res['n']} p50={res['p50']:.3f}ms p95={res['p95']:.3f}ms "
          f"p99={res['p99']:.3f}ms max={res['max']:.3f}ms mean={res['mean']:.3f}ms "
          f"read_bytes={res['read_bytes']} db_after={res['db_bytes_after']}")
    return res

shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK + "/off"); os.makedirs(WORK + "/on")
lines = measured_lines()
off = run_phase("off", False, lines)
on = run_phase("on", True, lines)
same = off["clean"] == on["clean"]
print("outputs identical:", same)
print(f"p50 on/off: {on['p50']:.3f}/{off['p50']:.3f} ms  ratio={off['p50']/max(on['p50'],1e-9):.2f}x")
print(f"read_bytes on/off: {on['read_bytes']}/{off['read_bytes']}")
ok = same and on["n"] == off["n"] and off["n"] > 3000
print("EQUALRAMTRACE:", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
