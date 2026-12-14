import subprocess, signal, time, os, shutil, math, sys

BIN = "/srv/storage/research/cargo-target/release/tursodb"
WORK = "/srv/storage/research/work/pbq-crash"
shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK)
DB = os.path.join(WORK, "crash.db")

def vec(seed, dims=256):
    vals = [f"{math.sin(seed + i * 0.01):.6f}" for i in range(dims)]
    return "vector32('[" + ",".join(vals) + "]')"

def run_sql(sql):
    p = subprocess.run([BIN, "--experimental-index-method", DB], input=sql, capture_output=True, text=True, timeout=300)
    return p.stdout + p.stderr

# Phase 1: committed setup (5 rows, autocommit each).
setup = "CREATE TABLE vectors(id INTEGER PRIMARY KEY, embedding);\n"
setup += "CREATE INDEX vectors_idx ON vectors USING pbq_vector (embedding);\n"
for i in range(1, 6):
    setup += f"INSERT INTO vectors VALUES ({i}, {vec(i)});\n"
out = run_sql(setup)
print("setup done; pbq dir exists:", os.path.isdir(DB + ".pbq-vectors_idx"))
print("manifest exists:", os.path.exists(os.path.join(DB + ".pbq-vectors_idx", "manifest")))

import struct
def manifest_gen():
    with open(os.path.join(DB + ".pbq-vectors_idx", "manifest"), "rb") as f:
        data = f.read()
    return struct.unpack_from("<Q", data, 12)[0]

gen_before = manifest_gen()
print("manifest gen before killed txn:", gen_before)

# Phase 2: BEGIN + INSERT, then SIGKILL before COMMIT.
proc = subprocess.Popen([BIN, "--experimental-index-method", DB], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                        stderr=subprocess.STDOUT, text=True)
proc.stdin.write("BEGIN;\n")
proc.stdin.write(f"INSERT INTO vectors VALUES (100, {vec(100)});\n")
proc.stdin.write(f"INSERT INTO vectors VALUES (101, {vec(101)});\n")
proc.stdin.flush()
time.sleep(2.0)
proc.send_signal(signal.SIGKILL)
proc.wait(timeout=30)
print(f"killed tursodb rc={proc.returncode} (expected -9)")

# Phase 3: reopen; uncommitted rows must be absent everywhere, committed rows present.
q = vec(3)
out_count = run_sql("SELECT count(*) FROM vectors;")
out_indexed = run_sql(f"SELECT id FROM vectors ORDER BY vector_distance_cos(embedding, {q}) LIMIT 10;")
out_scanned = run_sql(f"SELECT id FROM vectors NOT INDEXED ORDER BY vector_distance_cos(embedding, {q}) LIMIT 10;")
print("count after kill:", out_count.strip().splitlines()[-3:])
def ids(out):
    res = []
    for ln in out.splitlines():
        ln = ln.strip().strip("│").strip()
        if ln.isdigit():
            res.append(int(ln))
    return res
ci, cs = ids(out_indexed), ids(out_scanned)
print("indexed ids:", ci)
print("scanned ids:", cs)
ok = True
if 100 in ci or 101 in ci: ok = False; print("FAIL: uncommitted row visible via index")
if 100 in cs or 101 in cs: ok = False; print("FAIL: uncommitted row visible via scan")
if ci != cs: ok = False; print("FAIL: indexed != scanned")
if sorted(ci) != [1,2,3,4,5]: ok = False; print("FAIL: committed rows missing")
gen_after = manifest_gen()
print("manifest gen after kill+reopen:", gen_after)
if gen_after != gen_before:
    ok = False; print("FAIL: manifest moved for uncommitted txn (publish not WAL-tied)")
orphans = [f for f in os.listdir(DB + ".pbq-vectors_idx") if f.startswith("gen-") and int(f[4:24]) > gen_after]
print("orphan gen files after reopen:", orphans)
if orphans: ok = False; print("FAIL: orphan generation not GC'd at open")
print("SIGKILLTEST:", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
