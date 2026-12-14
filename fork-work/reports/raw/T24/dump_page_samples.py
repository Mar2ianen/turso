import subprocess, random, os

DB = "/srv/storage/research/work/anatase-copy/messages.db"
BIN = "/srv/storage/research/cargo-target/release/tursodb"
os.chdir(os.path.dirname(DB))

def query(sql):
    p = subprocess.run([BIN, "messages.db"], input=f".mode list\n{sql};\n",
                       capture_output=True, text=True, timeout=600)
    return [ln.strip() for ln in p.stdout.splitlines() if ln.strip()]

ps = int(query("PRAGMA page_size")[0])
cats = {
    "table-leaf": "SELECT pageno FROM dbstat WHERE name='messages' AND pagetype='leaf'",
    "table-overflow": "SELECT pageno FROM dbstat WHERE name='messages' AND pagetype='overflow'",
    "table-internal": "SELECT pageno FROM dbstat WHERE name='messages' AND pagetype='internal'",
    "fts-overflow": "SELECT pageno FROM dbstat WHERE name LIKE '%_fts_key' AND pagetype='overflow'",
    "fts-leaf": "SELECT pageno FROM dbstat WHERE name LIKE '%_fts_key' AND pagetype='leaf'",
}
rng = random.Random(42)
out = open("/srv/storage/research/work/anatase-copy/page_samples.bin", "wb")
index = open("/srv/storage/research/work/anatase-copy/page_samples.tsv", "w")
with open(DB, "rb") as f:
    for name, sql in cats.items():
        nums = [int(x) for x in query(sql)]
        rng.shuffle(nums)
        for pno in nums[:300]:
            f.seek((pno - 1) * ps)
            data = f.read(ps)
            assert len(data) == ps
            index.write(f"{name}\t{pno}\n")
            out.write(data)
out.close(); index.close()
print("wrote samples, page_size", ps)
