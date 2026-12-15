"""Regression battery for dbstat review findings N1-N17 (subset feasible here).
Compares Turso (this branch) vs SQLite 3.55 on identical files/queries.
"""
import subprocess, os, shutil, sys

BIN = "/srv/storage/research/work/dbstat-prod/tursodb-dbstat-new"
SQLITE = shutil.which("sqlite3")
WORK = "/srv/storage/research/work/dbstat-prod/regress"
shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK)

def both(dbfile, queries, turso_args=None):
    """queries: list of SQL strings (each run fresh process pair). Returns list of (sql, match, out_o, out_t)."""
    res = []
    for q in queries:
        o = subprocess.run([SQLITE, dbfile, q], capture_output=True, text=True, timeout=300)
        inp = ".mode list\n" + q + "\n"
        cmd = [BIN] + (turso_args or []) + [dbfile]
        t = subprocess.run(cmd, input=inp, capture_output=True, text=True, timeout=300)
        # Compare stdout only; Turso pager may log ERROR lines
        # to stderr on corrupt-page reads (known residual).
        oo, tt = o.stdout.strip(), t.stdout.strip()
        if t.stderr.strip():
            print(f"  [stderr-note turso] {t.stderr.strip()[:120]}")
        res.append((q, oo == tt, oo, tt))
    return res

def report(tag, dbfile, queries, turso_args=None):
    ok = True
    for q, same, oo, tt in both(dbfile, queries, turso_args):
        print(f"[{tag}] {'MATCH' if same else 'DIFF'} {q[:70]}")
        if not same:
            ok = False
            print("  oracle:", oo[:220].replace(chr(10), " / "))
            print("  turso :", tt[:220].replace(chr(10), " / "))
    return ok

allok = True

# N1: 400 tables -> interior sqlite_schema
db = os.path.join(WORK, "many.db")
gen = ["CREATE TABLE t%d(a TEXT); INSERT INTO t%d VALUES ('x');" % (i, i) for i in range(400)]
subprocess.run([SQLITE, db, "BEGIN;" + "".join(gen) + "COMMIT;"], check=True, timeout=600)
allok &= report("N1", db, [
    "SELECT count(*) FROM dbstat WHERE name='t399'",
    "SELECT count(*) FROM dbstat",
    "SELECT name,pageno FROM dbstat('main',1) WHERE name='t399'",
])

# N2/N3/N4/N5 argv cluster on fx (copy fx.db created earlier? recreate small)
db2 = os.path.join(WORK, "argv.db")
subprocess.run([SQLITE, db2, "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1,'a'),(2,'b'),(3,'c');"], check=True)
allok &= report("ARGV", db2, [
    "SELECT count(*) FROM dbstat('main',1) WHERE aggregate=1",
    "SELECT count(*) FROM dbstat WHERE aggregate=2",
    "SELECT count(*) FROM dbstat WHERE aggregate=0",
    "SELECT count(*) FROM dbstat WHERE aggregate='true'",
    "SELECT count(*) FROM dbstat WHERE aggregate='01'",
    "SELECT count(*) FROM dbstat WHERE aggregate='1abc'",
    "SELECT count(*) FROM dbstat(NULL)",
    "SELECT count(*) FROM dbstat(123)",
    "SELECT count(*) FROM dbstat WHERE name=123",
    "SELECT count(*) FROM dbstat WHERE name=NULL",
    "SELECT schema FROM dbstat('MAIN') LIMIT 1",
    "SELECT count(*) FROM dbstat WHERE schema='MAIN'",
])

# N17 header page-count 0
db3 = os.path.join(WORK, "hdr0.db")
shutil.copyfile(db2, db3)
with open(db3, "r+b") as f:
    f.seek(28)
    f.write((0).to_bytes(4, "big"))
allok &= report("N17", db3, ["SELECT count(*) FROM dbstat"])

# N7 truncated last page
db4 = os.path.join(WORK, "trunc.db")
shutil.copyfile(db2, db4)
with open(db4, "r+b") as f:
    f.truncate(os.path.getsize(db4) - 1000)
allok &= report("N7", db4, ["SELECT count(*) FROM dbstat WHERE name='t'"])

print("REGRESS:", "PASS" if allok else "FAIL (see DIFFs)")
sys.exit(0 if allok else 1)
