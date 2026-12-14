import subprocess, os, shutil, sys

BIN = "/srv/storage/research/work/simd-conf/tursodb-covxproc-on"
WORK = "/srv/storage/research/work/cov-xproc"
shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK)
DB = os.path.join(WORK, "msgs.db")
SHARED = os.path.join(WORK, "shared.cov")

def run(sql):
    p = subprocess.run([BIN, DB], input=sql, capture_output=True, text=True, timeout=300)
    return p.stdout + p.stderr

results = []

# Phase A: create table + bind + sync INCOMPLETE state.
out = run(
    "CREATE TABLE msgs(id INTEGER PRIMARY KEY, v TEXT);\n"
    "INSERT INTO msgs VALUES (1,'a'),(2,'b'),(3,'c');\n"
    f"SELECT cov_share_init('{SHARED}');\n"
    "SELECT cov_bind_table('msgs', 0, 1000);\n"
    "SELECT cov_share_sync();\n"
)
results.append(("A bind+sync incomplete persisted", os.path.exists(SHARED)))

# Phase B: NEW process loads shared incomplete state: planner
# guard must reject the aggregate cross-process.
out = run(f"SELECT cov_share_init('{SHARED}');\nSELECT count(*) FROM msgs;\n")
results.append(("B cross-process guard rejects incomplete", "incomplete coverage" in out))

# Phase A2: complete coverage, sync.
out = run(
    f"SELECT cov_share_init('{SHARED}');\n"
    "SELECT cov_mark_absent(0, 1000);\n"
    "SELECT cov_share_sync();\n"
)
# Phase B2: new process now sees complete coverage via sharing.
out = run(f"SELECT cov_share_init('{SHARED}');\nSELECT count(*) FROM msgs;\nSELECT sum(id) FROM msgs;\n")
results.append(("B2 cross-process complete -> exact count 3", "│        3 │" in out))
results.append(("B2 sum exact 6", "│       6 │" in out))

# Corrupt snapshot: fail-closed, no silent empty guard.
with open(SHARED, "wb") as f:
    f.write(b"garbage-not-a-snapshot")
out = run(f"SELECT cov_share_init('{SHARED}');\nSELECT count(*) FROM msgs;\n")
results.append(("C corrupt shared fails closed", "cov_share_init" in out and ("corrupt" in out.lower())))

for name, ok in results:
    print(f"{name}: {'PASS' if ok else 'FAIL'}")
ok = all(v for _, v in results)
print("COVXPROCDIFF:", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
