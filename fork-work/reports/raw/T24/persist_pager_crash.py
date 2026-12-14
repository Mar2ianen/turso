import subprocess, signal, time, os, shutil, struct, sys

BIN = "/srv/storage/research/cargo-target/release/tursodb"
WORK = "/srv/storage/research/work/persist-pager-crash"

def setup_sql():
    parts = ["CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);"]
    for i in range(1, 201):
        parts.append(f"INSERT INTO t VALUES ({i}, '{'x' * (i % 40 + 5)}-{i}');")
    return "\n".join(parts) + "\n"

def run(db, sql, env, timeout=600):
    p = subprocess.run([BIN, db], input=sql, capture_output=True, text=True, env=env, timeout=timeout)
    return p.stdout + p.stderr, p.returncode

def manifest_gen(mdir):
    with open(os.path.join(mdir, "manifest"), "rb") as f:
        return struct.unpack_from("<Q", f.read(), 12)[0]

shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK)
results = {}
for mode in ("on", "off"):
    d = os.path.join(WORK, mode)
    os.makedirs(d)
    db = os.path.join(d, "crash.db")
    mdir = os.path.join(d, "mirror.pc")
    env = dict(os.environ)
    if mode == "on":
        env["TURSO_PERSISTENT_PAGES_DIR"] = mdir
    else:
        env.pop("TURSO_PERSISTENT_PAGES_DIR", None)
    out, rc = run(db, setup_sql(), env)
    assert rc == 0, out[-500:]
    gen_before = manifest_gen(mdir) if mode == "on" else None
    # Killed transaction: BEGIN + INSERTs, SIGKILL before COMMIT.
    proc = subprocess.Popen([BIN, db], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, text=True, env=env)
    proc.stdin.write("BEGIN;\n")
    for i in range(9000, 9010):
        proc.stdin.write(f"INSERT INTO t VALUES ({i}, 'killed-{i}');\n")
    proc.stdin.flush()
    time.sleep(1.5)
    proc.send_signal(signal.SIGKILL)
    proc.wait(timeout=60)
    # Reopen + verify.
    out, rc = run(db, "PRAGMA integrity_check;\nSELECT count(*) FROM t;\nSELECT count(*) FROM t WHERE id>=9000;\n", env)
    lines = [ln.strip().strip("│").strip() for ln in out.splitlines()]
    nums = [int(x) for x in lines if x.lstrip("-").isdigit()]
    gen_after = manifest_gen(mdir) if mode == "on" else None
    mirror_files = sorted(os.listdir(mdir)) if mode == "on" else []
    ok = ("ok" in out) and nums[0] == 200 and nums[1] == 0
    if mode == "on":
        ok = ok and gen_after == gen_before and len(mirror_files) > 0
        print(f"[on] gen {gen_before} -> {gen_after}, mirror files={mirror_files}")
    else:
        ok = ok and not os.path.exists(mdir)
        print(f"[off] mirror dir absent={not os.path.exists(mdir)}")
    print(f"[{mode}] rc={rc} nums={nums} integrity_ok={'ok' in out} -> {'PASS' if ok else 'FAIL'}")
    results[mode] = ok
print("PERSISTPAGERCRASH:", "PASS" if all(results.values()) else "FAIL")
sys.exit(0 if all(results.values()) else 1)
