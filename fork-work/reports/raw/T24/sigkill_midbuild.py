import subprocess, signal, time, os, shutil, sys

BIN = "/srv/storage/research/cargo-target/release/tursodb"
SRC = "/srv/storage/research/work/anatase-copy/messages.db"
WORK = "/srv/storage/research/work/fts16384"
DB = os.path.join(WORK, "kill.db")
shutil.copyfile(SRC, DB)
for suf in ("-wal", "-shm"):
    try: os.remove(DB + suf)
    except FileNotFoundError: pass

def run(sql, timeout=1200):
    p = subprocess.run([BIN, "--experimental-index-method", DB], input=sql,
                       capture_output=True, text=True, timeout=timeout)
    return p.stdout + p.stderr, p.returncode

def nums(out):
    res = []
    for ln in out.splitlines():
        ln = ln.strip().strip("│").strip()
        if ln.lstrip("-").isdigit():
            res.append(int(ln))
    return res

out, rc = run("DROP INDEX messages_ru_stem_fts;\nSELECT count(*) FROM messages;\n")
print("drop rc", rc, "rows", nums(out), flush=True)
assert rc == 0 and nums(out)[0] == 2260410

# Start CREATE INDEX (full build ~19s) and SIGKILL mid-build.
proc = subprocess.Popen([BIN, "--experimental-index-method", DB],
                        stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                        stderr=subprocess.STDOUT, text=True)
proc.stdin.write("CREATE INDEX messages_ru_stem_fts ON messages USING fts (text) WITH (tokenizer = 'ru_stem');\n")
proc.stdin.flush()
time.sleep(6.0)
proc.send_signal(signal.SIGKILL)
proc.wait(timeout=60)
print(f"killed mid-build rc={proc.returncode}", flush=True)

out, rc = run("PRAGMA integrity_check;\nSELECT count(*) FROM messages;\nSELECT count(*) FROM sqlite_schema WHERE name='messages_ru_stem_fts';\n")
print("after kill integrity/count/index_exists:", nums(out), "tail:", out.strip().splitlines()[-3:], flush=True)
ok = True
if "ok" not in out: ok = False; print("FAIL integrity")
if nums(out)[0] != 2260410: ok = False; print("FAIL row count changed")
idx_present = nums(out)[1] if len(nums(out)) > 1 else None
print("index present after kill (expect 0 = CREATE rolled back):", idx_present)

# Recovery: recreate fully and verify MATCH counts match the clean rebuild.
t0 = time.time()
out, rc = run("CREATE INDEX messages_ru_stem_fts ON messages USING fts (text) WITH (tokenizer = 'ru_stem');\n"
              "SELECT count(*) FROM messages WHERE text MATCH 'привет';\n"
              "SELECT count(*) FROM messages WHERE text MATCH 'время';\n"
              "PRAGMA integrity_check;\n")
print(f"recreate rc={rc} wall={time.time()-t0:.1f}s nums={nums(out)}", flush=True)
if rc != 0 or "ok" not in out: ok = False
if nums(out)[:2] != [21270, 7596]: ok = False; print("FAIL match counts after recovery")
print("SIGKILLMIDBUILD:", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
