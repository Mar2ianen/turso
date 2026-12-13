import time, sys
import zstandard as zstd

HEX = "/srv/storage/research/work/anatase-copy/texts-hex.txt"
t0 = time.time()
recs = []
with open(HEX, encoding="ascii") as f:
    for line in f:
        line = line.strip()
        recs.append(bytes.fromhex(line) if line else b"")
raw_total = sum(len(r) for r in recs)
print(f"loaded {len(recs)} records, raw={raw_total} bytes ({raw_total/1048576:.1f} MiB) in {time.time()-t0:.1f}s", flush=True)
blob = b"\n".join(recs)  # stream bound basis (record separator included)
print(f"joined stream: {len(blob)} bytes", flush=True)

def stream_size(data, level):
    cctx = zstd.ZstdCompressor(level=level)
    return len(cctx.compress(data))

for lvl in (3, 5, 19):
    t0 = time.time()
    s = stream_size(blob, lvl)
    print(f"STREAM zstd-{lvl}: {s} B ({s/raw_total:.3f}x) in {time.time()-t0:.1f}s", flush=True)

# Chunked: independent blocks over the joined stream + offset table (8 B/entry)
for chunk in (4096, 16384, 65536, 262144):
    t0 = time.time()
    tot = 0
    n = 0
    cctx = zstd.ZstdCompressor(level=3)
    for i in range(0, len(blob), chunk):
        tot += len(cctx.compress(blob[i:i+chunk]))
        n += 1
    print(f"CHUNKED {chunk//1024}KiB zstd-3: {tot} B + {8*n} B table = {tot+8*n} B ({(tot+8*n)/raw_total:.3f}x, {n} chunks) in {time.time()-t0:.1f}s", flush=True)

# Per-record with shared dictionary (trained on 100k sample)
sample = recs[:100000]
t0 = time.time()
try:
    dict_data = zstd.train_dictionary(sample, dictionary_size=110*1024)
    print(f"dict trained: {len(dict_data)} B in {time.time()-t0:.1f}s", flush=True)
except Exception as e:
    print("train_dictionary failed:", e)
    dict_data = b""
    # fallback: first 110KB of blob as pseudo-dict via content dictionary API below

def per_record(dict_bytes, level, limit=None):
    cctx = zstd.ZstdCompressor(level=level, dict_data=dict_bytes if dict_bytes else None)
    tot_raw = 0
    tot_comp = 0
    tot_adapt = 0  # min(raw, comp) + 1B tag/record
    n_short_raw = 0
    items = recs if limit is None else recs[:limit]
    for r in items:
        comp = cctx.compress(r)
        tot_raw += len(r)
        tot_comp += len(comp)
        if len(comp) + 1 < len(r):
            tot_adapt += len(comp) + 1
        else:
            tot_adapt += len(r) + 1
            n_short_raw += 1
    return tot_raw, tot_comp, tot_adapt, n_short_raw

for lvl in (3, 5):
    t0 = time.time()
    raw, comp, adapt, nshort = per_record(dict_data, lvl)
    print(f"PERRECORD dict zstd-{lvl}: comp={comp} B ({comp/raw:.3f}x) adaptive={adapt} B ({adapt/raw:.3f}x) raw-kept records={nshort}/{len(recs)} in {time.time()-t0:.1f}s", flush=True)

# No-dict per-record baseline (level 3), first 200k sample extrapolated
t0 = time.time()
raw, comp, adapt, nshort = per_record(b"", 3, limit=200000)
scale = len(recs) / 200000
print(f"PERRECORD nodict zstd-3 (200k sample x{scale:.1f}): comp~{comp*scale:.0f} B ({comp/raw:.3f}x) adaptive~{adapt*scale:.0f} B ({adapt/raw:.3f}x) raw-kept={nshort}/200000 in {time.time()-t0:.1f}s", flush=True)

# Length distribution stats for adaptive threshold discussion
import statistics
lens = sorted(len(r) for r in recs)
def pct(p):
    return lens[min(len(lens)-1, int(p*len(lens)))]
print(f"len p50={pct(0.5)} p90={pct(0.9)} p99={pct(0.99)} max={lens[-1]} empty={sum(1 for x in lens if x==0)}", flush=True)
print("DONE")
