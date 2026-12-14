import sqlite3, subprocess, shutil, os, sys

BIN = "/srv/storage/research/cargo-target/release/tursodb"
SQL = "SELECT name,path,pageno,pagetype,ncell,payload,unused,mx_payload FROM dbstat ORDER BY name,pageno"

def turso_rows(dbpath):
    tmp = "/srv/storage/research/work/dbstat-fix/turso-copy.db"
    shutil.copyfile(dbpath, tmp)
    for suf in ("-wal", "-shm"):
        try: os.remove(tmp + suf)
        except FileNotFoundError: pass
    p = subprocess.run([BIN, tmp], input=f".mode list\n{SQL};\n",
                       capture_output=True, text=True, timeout=600)
    rows = []
    for ln in p.stdout.splitlines():
        if not ln.strip(): continue
        parts = ln.split("|")
        if len(parts) != 8: continue
        name, path, pageno, pagetype, ncell, payload, unused, mx = parts
        rows.append((name, path, int(pageno), pagetype, int(ncell), int(payload), int(unused), int(mx)))
    return rows

def sqlite_rows(dbpath):
    con = sqlite3.connect(f"file:{dbpath}?mode=ro", uri=True)
    rows = con.execute(SQL).fetchall()
    con.close()
    return rows

ok_all = True
for db in sys.argv[1:]:
    a = sqlite_rows(db)
    b = turso_rows(db)
    sa, sb = sorted(a, key=lambda r: (r[0], r[2])), sorted(b, key=lambda r: (r[0], r[2]))
    print(f"== {os.path.basename(db)}: sqlite={len(sa)} rows turso={len(sb)} rows")
    if sa == sb:
        print("  MATCH (per-page, all columns incl path)")
        continue
    ok_all = False
    ma = {(r[0], r[2]): r for r in sa}
    mb = {(r[0], r[2]): r for r in sb}
    shown = 0
    for k in sorted(set(ma) | set(mb)):
        if ma.get(k) != mb.get(k):
            print(f"  DIFF {k}:\n    sqlite={ma.get(k)}\n    turso ={mb.get(k)}")
            shown += 1
            if shown >= 15: break
print("OVERALL:", "MATCH" if ok_all else "DIFFER")
