import subprocess, random, time, os, lzma
import zstandard as zstd
import lz4.block

DB = "/srv/storage/research/work/anatase-copy/messages.db"
BIN = "/srv/storage/research/cargo-target/release/tursodb"
os.chdir(os.path.dirname(DB))

def query(sql):
    p = subprocess.run([BIN, "messages.db"], input=f".mode list\n{sql};\n",
                       capture_output=True, text=True, timeout=600)
    return [ln.strip() for ln in p.stdout.splitlines() if ln.strip()]

ps = int(query("PRAGMA page_size")[0])
total_pages = os.path.getsize(DB) // ps
print(f"page_size={ps} total_pages={total_pages}", flush=True)

cats = {
    "table-leaf": "SELECT pageno FROM dbstat WHERE name='messages' AND pagetype='leaf'",
    "table-overflow": "SELECT pageno FROM dbstat WHERE name='messages' AND pagetype='overflow'",
    "table-internal": "SELECT pageno FROM dbstat WHERE name='messages' AND pagetype='internal'",
    "fts-overflow": "SELECT pageno FROM dbstat WHERE name LIKE '%_fts_key' AND pagetype='overflow'",
    "fts-leaf": "SELECT pageno FROM dbstat WHERE name LIKE '%_fts_key' AND pagetype='leaf'",
}
all_pages = set()
cat_pages = {}
for name, sql in cats.items():
    nums = [int(x) for x in query(sql)]
    cat_pages[name] = nums
    all_pages.update(nums)
    print(f"{name}: {len(nums)} pages", flush=True)
free = [p for p in range(1, total_pages + 1) if p not in all_pages and p != 1]
print(f"free/other (excluded from payload): {len(free)} pages", flush=True)

rng = random.Random(42)
def sample(nums, n=300):
    s = list(nums); rng.shuffle(s); return s[:n]

_f = open(DB, "rb")
def read_page(pno):
    _f.seek((pno - 1) * ps)
    return _f.read(ps)

def bench_codec(pages, enc, dec, label):
    t0 = time.perf_counter(); sizes = 0; ok = True
    for raw in pages:
        c = enc(raw); sizes += len(c)
        if dec(c, len(raw)) != raw: ok = False
    enc_t = time.perf_counter() - t0
    # decode-only timing
    comp = [enc(r) for r in pages]
    t0 = time.perf_counter()
    for c, raw in zip(comp, pages):
        dec(c, len(raw))
    dec_t = time.perf_counter() - t0
    n = len(pages)
    print(f"  {label}: ratio={sizes/(n*ps):.4f} enc={n*ps/enc_t/1e6:.0f}MB/s dec={n*ps/dec_t/1e6:.0f}MB/s rt_ok={ok}", flush=True)
    return sizes / (n * ps)

lzma_filters = [{"id": lzma.FILTER_LZMA2, "preset": 6}]
codecs = [
    ("lz4", lambda r: lz4.block.compress(r, store_size=False),
     lambda c, n: lz4.block.decompress(c, uncompressed_size=n)),
    ("zstd-1", lambda r: zstd.ZstdCompressor(level=1).compress(r),
     lambda c, n: zstd.ZstdDecompressor().decompress(c, max_output_size=n)),
    ("zstd-3", lambda r: zstd.ZstdCompressor(level=3).compress(r),
     lambda c, n: zstd.ZstdDecompressor().decompress(c, max_output_size=n)),
    ("zstd-19", lambda r: zstd.ZstdCompressor(level=19).compress(r),
     lambda c, n: zstd.ZstdDecompressor().decompress(c, max_output_size=n)),
    ("lzma2-6", lambda r: lzma.compress(r, format=lzma.FORMAT_XZ, filters=lzma_filters),
     lambda c, n: lzma.decompress(c, format=lzma.FORMAT_XZ)),
]

for name, nums in list(cat_pages.items()) + [("free-excluded", free)]:
    sel = sample(nums)
    if not sel: continue
    pages = [read_page(p) for p in sel]
    print(f"== {name} sample_n={len(sel)} (of {len(nums)})", flush=True)
    for label, enc, dec in codecs:
        bench_codec(pages, enc, dec, label)
print("DONE")
