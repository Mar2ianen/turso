"""Two-process automatic-refresh differential.

Process B stays alive across process A's revocation publish.
B never calls cov_share_refresh: its second count(*) must
still fail with incomplete coverage (auto-refresh at guard
time), then succeed again after A re-completes coverage.
"""
import subprocess, os, shutil, sys, select, time

BIN = "/srv/storage/research/work/simd-conf/tursodb-covauto-on"
WORK = "/srv/storage/research/work/cov-autorefresh"
shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK)
DB = os.path.join(WORK, "msgs.db")
SHARED = os.path.join(WORK, "shared.cov")

def run(sql, db=None):
    # A publishes via :memory: — coverage state lives in the
    # shared file, and B holds msgs.db's file lock while alive.
    p = subprocess.run([BIN, db or DB], input=sql, capture_output=True, text=True, timeout=300)
    return p.stdout + p.stderr

def read_until(proc, marker, timeout=60):
    out = []
    fd = proc.stdout.fileno()
    buf = ""
    deadline = time.time() + timeout
    while time.time() < deadline:
        if marker in buf:
            break
        r, _, _ = select.select([fd], [], [], 1.0)
        if r:
            chunk = os.read(fd, 65536).decode(errors="replace")
            if not chunk:
                break
            buf += chunk
    return buf

def send(proc, sql, marker):
    proc.stdin.write(sql + "\nSELECT '" + marker + "';\n")
    proc.stdin.flush()
    return read_until(proc, marker)

# Setup: table + complete coverage synced by process A.
out = run(
    "CREATE TABLE msgs(id INTEGER PRIMARY KEY, v TEXT);\n"
    "INSERT INTO msgs VALUES (1,'a'),(2,'b'),(3,'c');\n"
    f"SELECT cov_share_init('{SHARED}');\n"
    "SELECT cov_bind_table('msgs', 0, 1000);\n"
    "SELECT cov_mark_absent(0, 1000);\n"
    "SELECT cov_share_sync();\n"
)
assert os.path.exists(SHARED), out

results = []
# Process B: long-lived.
env = dict(os.environ)
b = subprocess.Popen([BIN, DB], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                     stderr=subprocess.STDOUT, text=True, env=env, bufsize=1)
out = send(b, f"SELECT cov_share_init('{SHARED}');", "BINITDONE")
results.append(("B init ok", "BINITDONE" in out))
out = send(b, "SELECT count(*) FROM msgs;", "BCOUNT1")
results.append(("B count=3 while complete", "count(*)" in out and "│        3 │" in out))

# Process A revokes coverage and publishes (B does NOT refresh).
out = run(
    f"SELECT cov_share_init('{SHARED}');\n"
    "SELECT cov_reset();\n"
    "SELECT cov_bind_table('msgs', 0, 1000);\n"
    "SELECT cov_share_sync();\n",
    db=":memory:",
)
out = send(b, "SELECT count(*) FROM msgs;", "BCOUNT2")
results.append(("B sees revocation WITHOUT explicit refresh",
                "incomplete coverage" in out and "(0, 1000)" in out))

# Process A restores completeness; B auto-refreshes again.
out = run(
    f"SELECT cov_share_init('{SHARED}');\n"
    "SELECT cov_mark_absent(0, 1000);\n"
    "SELECT cov_share_sync();\n",
    db=":memory:",
)
out = send(b, "SELECT count(*) FROM msgs;", "BCOUNT3")
results.append(("B sees restored coverage without explicit refresh",
                "│        3 │" in out))

b.stdin.close()
b.wait(timeout=60)

for name, ok in results:
    print(f"{name}: {'PASS' if ok else 'FAIL'}")
ok = all(v for _, v in results)
print("COVAUTOREFRESH:", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
