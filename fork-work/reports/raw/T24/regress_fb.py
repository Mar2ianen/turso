import shutil, subprocess, os, sqlite3
WORK = "/srv/storage/research/work/dbstat-prod/fb"
os.makedirs(WORK, exist_ok=True)
src = os.path.join(WORK, "base.db")
if os.path.exists(src):
    os.remove(src)
c = sqlite3.connect(src)
c.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT)")
c.execute("INSERT INTO t VALUES (1,'a'),(2,'b')")
c.commit(); c.close()
ok = True
for nxt in (100, 202, 203, 204, 205):
    p = os.path.join(WORK, f"fb{nxt}.db")
    shutil.copyfile(src, p)
    with open(p, "r+b") as f:
        f.seek(4096 + 1); f.write((200).to_bytes(2, "big"))
        f.seek(4096 + 200); f.write(nxt.to_bytes(2, "big")); f.write((10).to_bytes(2, "big"))
    o = subprocess.run(["sqlite3", p, "SELECT * FROM dbstat WHERE name='t';"], capture_output=True, text=True, timeout=120)
    t = subprocess.run(["/srv/storage/research/work/dbstat-prod/tursodb-dbstat-new", p],
                       input=".mode list\nSELECT * FROM dbstat WHERE name='t';\n",
                       capture_output=True, text=True, timeout=120,
                       env={**os.environ, "TMPDIR": "/srv/storage/research/tmp"})
    oo, tt = o.stdout.strip(), t.stdout.strip()
    m = oo == tt
    ok = ok and m
    print(f"fb next={nxt}: {'MATCH' if m else 'DIFF'}")
    if not m:
        print(" oracle:", oo)
        print(" turso :", tt)
print("FBREGRESS:", "PASS" if ok else "FAIL")
