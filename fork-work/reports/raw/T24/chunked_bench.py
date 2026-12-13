import time, struct, random
import zstandard as zstd
import lz4.block

HEX="/srv/storage/research/work/anatase-copy/texts-hex.txt"
recs=[]
with open(HEX) as f:
    for line in f:
        line=line.strip()
        recs.append(bytes.fromhex(line) if line else b"")
raw_total=sum(len(r) for r in recs)
print(f"records={len(recs)} raw={raw_total}", flush=True)

def bench(kind, target):
    # record-aligned chunks: accumulate len-prefixed records until >= target
    chunks=[]  # (raw_bytes, [record indices])
    cur=bytearray(); cur_idx=[]
    for i,r in enumerate(recs):
        cur += struct.pack("<I",len(r)); cur += r; cur_idx.append(i)
        if len(cur) >= target:
            chunks.append((bytes(cur),cur_idx)); cur=bytearray(); cur_idx=[]
    if cur_idx: chunks.append((bytes(cur),cur_idx))
    # per-record (chunk_id, offset_in_chunk)
    pos={}
    for ci,(raw,idxs) in enumerate(chunks):
        p=0
        for ri in idxs:
            pos[ri]=(ci,p); p+=4+len(recs[ri])
    cctx = zstd.ZstdCompressor(level=3) if kind=="zstd" else None
    t0=time.time(); comp=[]
    for raw,_ in chunks:
        comp.append(cctx.compress(raw) if kind=="zstd" else lz4.block.compress(raw, store_size=False))
    ct=time.time()-t0
    total=sum(len(c) for c in comp)+8*len(comp)
    dcctx = zstd.ZstdDecompressor() if kind=="zstd" else None
    rng=random.Random(42)
    lat=[]
    for _ in range(3000):
        ri=rng.randrange(len(recs))
        ci,p=pos[ri]
        t=time.perf_counter()
        raw = dcctx.decompress(comp[ci], max_output_size=len(chunks[ci][0])) if kind=="zstd" else lz4.block.decompress(comp[ci], uncompressed_size=len(chunks[ci][0]))
        ln=struct.unpack_from("<I",raw,p)[0]
        assert raw[p+4:p+4+ln]==recs[ri]
        lat.append((time.perf_counter()-t)*1e6)
    lat.sort()
    def pct(q): return lat[min(len(lat)-1,int(q*len(lat)))]
    t=time.perf_counter()
    seg=chunks[len(chunks)//2][0]
    if kind=="zstd": cctx.compress(seg)
    else: lz4.block.compress(seg, store_size=False)
    app=(time.perf_counter()-t)*1e6
    print(f"{kind} chunk~{target//1024}KiB: chunks={len(chunks)} total={total} B ({total/raw_total:.3f}x rawtexts) compress_all={ct:.1f}s randread p50={pct(0.5):.0f}us p95={pct(0.95):.0f}us p99={pct(0.99):.0f}us rewrite_chunk={app:.0f}us", flush=True)

for chunk in (4096,16384,65536,262144):
    bench("zstd",chunk)
for chunk in (16384,65536):
    bench("lz4",chunk)
print("DONE")
