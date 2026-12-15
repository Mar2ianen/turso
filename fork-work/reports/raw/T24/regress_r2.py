import subprocess, os, shutil, sys, struct

BIN = "/srv/storage/research/work/dbstat-prod/tursodb-dbstat-new"
SQLITE = shutil.which("sqlite3")
WORK = "/srv/storage/research/work/dbstat-prod/regress2"
shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK)

def both(db, q):
    o = subprocess.run([SQLITE, db, q], capture_output=True, text=True, timeout=300)
    t = subprocess.run([BIN, db], input=".mode list\n" + q + "\n", capture_output=True,
                       text=True, timeout=300, env={**os.environ, "TMPDIR": "/srv/storage/research/tmp"})
    return o.stdout.strip(), t.stdout.strip()

def find_root(db, name):
    out = subprocess.run([SQLITE, db, f"SELECT rootpage FROM sqlite_schema WHERE name='{name}'"],
                         capture_output=True, text=True).stdout.strip()
    return int(out)

def patch_page(pgno, offset_in_page, data_bytes):
    with open(patch_path, "r+b") as f:
        f.seek((pgno - 1) * 4096 + offset_in_page)
        f.write(data_bytes)

results = []
def check(tag, base_db, mutate):
    global patch_path
    src = os.path.join(WORK, tag + "-src.db")
    patch_path = os.path.join(WORK, tag + ".db")
    shutil.copyfile(base_db, patch_path)
    mutate()
    q = "SELECT name,path,pageno,pagetype,ncell,payload,unused,mx_payload FROM dbstat WHERE name='tix' ORDER BY path"
    o, t = both(patch_path, q)
    ok = o == t
    results.append(ok)
    print(f"[{tag}] {'MATCH' if ok else 'DIFF'}")
    if not ok:
        print(" oracle:", o[:300].replace("\n", " / "))
        print(" turso :", t[:300].replace("\n", " / "))

# Build base: 2000-row table + index tix (interior index root)
base = os.path.join(WORK, "base.db")
subprocess.run([SQLITE, base,
  "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);"
  "CREATE INDEX tix ON t(v);"
  "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n<2000) "
  "INSERT INTO t SELECT n, printf('key-%06d-%.*c', n, 30, 'x') FROM c;"],
  check=True, timeout=600)
root = find_root(base, "tix")
print("tix root =", root)

def hdr_ncell(pgno):
    with open(patch_path, "rb") as f:
        f.seek((pgno - 1) * 4096)
        hdr = f.read(16)
    import struct as st
    return st.unpack(">H", hdr[3:5])[0]

def cell_ptr_off(pgno, ci):
    return 12 + ci * 2

# R2-4a: cell1 ptr := 0
def mut_a():
    patch_page(root, cell_ptr_off(root, 1), (0).to_bytes(2, "big"))
check("cell1-zero", base, mut_a)

# R2-4b: rightmost := 0 (interior header rightmost at +8)
def mut_b():
    patch_page(root, 8, (0).to_bytes(4, "big"))
check("rightmost0", base, mut_b)

# R2-4c: cell1 payload varint := FF.. (corrupt payload length)
def mut_c():
    with open(patch_path, "rb") as f:
        f.seek((root - 1) * 4096)
        page = bytearray(f.read(4096))
    import struct as st
    off = st.unpack(">H", page[14:16])[0]
    # interior index cell: 4-byte child + payload varint at off+4
    patch_page(root, off + 4, b"\xff" * 9)
check("cell1-varint", base, mut_c)

print("REGRESS2:", "PASS" if all(results) else "FAIL")
sys.exit(0 if all(results) else 1)
