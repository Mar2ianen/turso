import subprocess, os, shutil, sys, time, statistics

BIN = "/srv/storage/research/cargo-target/release/tursodb"
WORK = "/srv/storage/research/work/tier-trace"

def setup_sql():
    parts = ["PRAGMA cache_size=32;", "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT, n REAL);"]
    for i in range(1, 3001):
        txt = ("row-%04d-" % i) + ("lorem ipsum dolor sit amet consectetur " * (i % 9))
        parts.append(f"INSERT INTO t VALUES ({i}, '{txt}', {i * 0.5:.2f});")
    return "\n".join(parts) + "\n"

def query_sql():
    parts = []
    for rep in range(40):
        for i in range(1, 3001, 37):
            parts.append(f"SELECT id, substr(v,1,30) FROM t WHERE id={i};")
        parts.append("SELECT count(*), sum(n) FROM t;")
    return "\n".join(parts) + "\n"

def run_once(env_on, tag, queries):
    d = os.path.join(WORK, tag)
    env = dict(os.environ)
    if env_on:
        env["TURSO_COMPRESSED_CACHE_TOTAL"] = "524288"
    else:
        env.pop("TURSO_COMPRESSED_CACHE_TOTAL", None)
    db = os.path.join(d, "trace.db")
    p = subprocess.run([BIN, db], input=queries, capture_output=True, text=True, env=env, timeout=900)
    return p.stdout, p.returncode

shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK + "/off"); os.makedirs(WORK + "/on")
for tag in ("off", "on"):
    env = dict(os.environ)
    if tag == "on":
        env["TURSO_COMPRESSED_CACHE_TOTAL"] = "524288"
    db = os.path.join(WORK, tag, "trace.db")
    subprocess.run([BIN, db], input=setup_sql(), capture_output=True, text=True, env=env, timeout=900, check=True)

queries = query_sql()
results = {}
for tag, on in (("off", False), ("on", True)):
    times = []
    outs = []
    for _ in range(3):
        t0 = time.perf_counter()
        out, rc = run_once(on, tag, queries)
        times.append(time.perf_counter() - t0)
        outs.append(out)
        assert rc == 0
    results[tag] = (statistics.median(times), outs[0])
    print(f"{tag}: runs={[f'{t:.2f}s' for t in times]} median={statistics.median(times):.2f}s outbytes={len(outs[0])}")
same = results["off"][1] == results["on"][1]
print("TRACE outputs identical:", same)
print(f"TRACE median speedup on/off: {results['off'][0]/results['on'][0]:.2f}x")
sys.exit(0 if same else 1)
