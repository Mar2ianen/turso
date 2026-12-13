import time
import zstandard as zstd

HEX = "/srv/storage/research/work/anatase-copy/texts-hex.txt"
DICT = "/srv/storage/research/work/anatase-copy/chatdict.zstd"
recs = []
with open(HEX, encoding="ascii") as f:
    for line in f:
        line = line.strip()
        recs.append(bytes.fromhex(line) if line else b"")
dict_bytes = open(DICT, "rb").read()
dict_data = zstd.ZstdCompressionDict(dict_bytes)
print(f"dict {len(dict_bytes)} B, records {len(recs)}", flush=True)

for lvl in (3, 5):
    t0 = time.time()
    cctx = zstd.ZstdCompressor(level=lvl, dict_data=dict_data)
    raw = comp = adapt = 0
    raw_kept = 0
    for r in recs:
        c = cctx.compress(r)
        raw += len(r)
        comp += len(c)
        if len(c) + 1 < len(r):
            adapt += len(c) + 1
        else:
            adapt += len(r) + 1
            raw_kept += 1
    print(f"PERRECORD dict110K zstd-{lvl}: comp={comp} ({comp/raw:.3f}x) adaptive={adapt} ({adapt/raw:.3f}x) raw-kept={raw_kept}/{len(recs)} in {time.time()-t0:.1f}s", flush=True)

# Length-prefixed chunked variant: records with u32 len prefix inside chunk,
# 64KiB raw chunks, zstd-3, random access = decompress one chunk.
# (stream equivalent already measured: 52.9MB; prefix adds 4B/record raw side
#  before compression, ~9MB raw, compressed effect small; measure exactly.)
import struct
t0 = time.time()
blob = b"".join(struct.pack("<I", len(r)) + r for r in recs)
cctx = zstd.ZstdCompressor(level=3)
tot = 0
n = 0
for i in range(0, len(blob), 65536):
    tot += len(cctx.compress(blob[i:i+65536]))
    n += 1
print(f"CHUNKED64KiB lenprefixed zstd-3: {tot} B + {8*n} table ({(tot+8*n)/152105885:.3f}x of raw texts) in {time.time()-t0:.1f}s", flush=True)
print("DONE")
