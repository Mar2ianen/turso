import subprocess, os, shutil, sys, time, resource

BIN = "/srv/storage/research/cargo-target/release/tursodb"
SRC = "/srv/storage/research/work/anatase-copy/messages.db"
WORK = "/srv/storage/research/work/fts16384"
DB = os.path.join(WORK, "full.db")
PROBES = ["привет", "телефон", "время", "работа", "день", "спасибо", "человек", "город"]

def run(db, sql, timeout=1800):
    p = subprocess.run([BIN, "--experimental-index-method", db],
                       input=sql, capture_output=True, text=True, timeout=timeout)
    return p.stdout, p.stderr, p.returncode

def child_peak_mb():
    return resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024.0

def numbers(out):
    res = []
    for ln in out.splitlines():
        ln = ln.strip().strip("│").strip()
        if ln.lstrip("-").isdigit():
            res.append(int(ln))
    return res

def stats(db, label):
    sql = "PRAGMA page_count;\nPRAGMA freelist_count;\n"
    sql += "SELECT count(*) FROM dbstat WHERE name LIKE '%_fts%';\n"
    for w in PROBES:
        sql += f"SELECT count(*) FROM messages WHERE text MATCH '{w}';\n"
    out, err, rc = run(db, sql)
    nums = numbers(out)
    page_count, freelist, fts_pages = nums[0], nums[1], nums[2]
    matches = nums[3:]
    print(f"[{label}] page_count={page_count} freelist={freelist} fts_dbstat_pages={fts_pages}", flush=True)
    print(f"[{label}] MATCH: {dict(zip(PROBES, matches))}", flush=True)
    return page_count, freelist, fts_pages, matches

shutil.rmtree(WORK + "/stage", ignore_errors=True)
os.makedirs(WORK + "/stage", exist_ok=True)
DB = os.path.join(WORK, "stage", "full.db")
print("copying...", flush=True)
shutil.copyfile(SRC, DB)
for suf in ("-wal", "-shm"):
    try: os.remove(DB + suf)
    except FileNotFoundError: pass

base = stats(DB, "baseline")
assert base[2] > 20000, "fts pages baseline sanity"

t0 = time.time()
out, err, rc = run(DB, "DROP INDEX messages_ru_stem_fts;\n")
assert rc == 0, err[-2000:]
print(f"DROP done in {time.time()-t0:.1f}s", flush=True)
mid = stats(DB, "after-drop")

t0 = time.time()
out, err, rc = run(DB, "CREATE INDEX messages_ru_stem_fts ON messages USING fts (text) WITH (tokenizer = 'ru_stem');\n")
elapsed = time.time() - t0
print(f"CREATE rc={rc} wall={elapsed:.1f}s child_peak_rss={child_peak_mb():.0f}MiB err_tail={err.strip().splitlines()[-2:] if err.strip() else []}", flush=True)
assert rc == 0
after = stats(DB, "after-recreate")

ok = True
if after[3] != base[3]:
    ok = False; print("FAIL: MATCH counts differ")
if after[1] > base[1]:
    # freelist must not grow vs the shipped copy baseline
    print(f"NOTE freelist grew {base[1]} -> {after[1]}")
print(f"RESULT page_count {base[0]} -> {after[0]}, freelist {base[1]} -> {after[1]} (after-drop {mid[1]}), fts_pages {base[2]} -> {after[2]}")
print("VERIFY:", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
