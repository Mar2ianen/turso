"""Parallel GGUF embedding via llama.cpp servers (CUDA 18081 + CPU 18082).

Dynamic work queue: worker threads pull the next length-grouped batch
when free (no static split). Single writer thread appends rows in
completion order; corpus_ids.tsv is the source of truth for resume.
Truncation: char cap (same for both workers). Output: full 768d f32,
L2-normalized, row i of {kind}.bin <-> line i of {kind}_ids.tsv.
"""
import json, os, shutil, sys, threading, time
import numpy as np
sys.path.insert(0, "/srv/storage/research/work")
from embed_lib import CUDA_URL, CPU_URL, load_tsv, embed_batch

DIMS = 768
QPREFIX = "task: search result | query: "
CHARCAP = 1200
BATCH = 16

def free_gb(path):
    return shutil.disk_usage(path).free / 1e9

class Writer(threading.Thread):
    def __init__(self, out_bin, out_ids):
        super().__init__(daemon=True)
        self.fb = open(out_bin, "ab")
        self.fi = open(out_ids, "a", encoding="utf-8")
        self.q = __import__("queue").Queue(maxsize=64)
        self.written = 0
        self.lock = threading.Lock()
    def put(self, ids, arr):
        self.q.put((ids, arr))
    def run(self):
        while True:
            item = self.q.get()
            if item is None:
                break
            ids, arr = item
            arr.astype("<f4").tofile(self.fb)
            for d in ids:
                self.fi.write(d + "\n")
            self.fb.flush(); self.fi.flush()
            if self.q.empty():
                os.fsync(self.fb.fileno()); os.fsync(self.fi.fileno())
            with self.lock:
                self.written += len(ids)
            self.q.task_done()
    def stop(self):
        self.q.join(); self.q.put(None); self.join()
        self.fb.close(); self.fi.close()

def prepare_output(out_bin, out_ids):
    """Truncate bin/ids to consistent prefix; return done id set."""
    n_ids = 0
    if os.path.exists(out_ids):
        with open(out_ids, encoding="utf-8") as f:
            lines = f.read().splitlines()
        n_ids = len(lines)
    else:
        lines = []
    n_bin = os.path.getsize(out_bin) // (DIMS * 4) if os.path.exists(out_bin) else 0
    n = min(n_ids, n_bin)
    if os.path.exists(out_bin) and os.path.getsize(out_bin) != n * DIMS * 4:
        with open(out_bin, "r+b") as f:
            f.truncate(n * DIMS * 4)
    if n_ids != n:
        with open(out_ids, "w", encoding="utf-8") as f:
            f.write("".join(x + "\n" for x in lines[:n]))
    return set(lines[:n])

def run_kind(base, outdir, kind, tsv_path, prefix, charcap, limit=0):
    ids, texts = load_tsv(tsv_path)
    if prefix:
        texts = [prefix + t for t in texts]
    if charcap:
        texts = [t[:charcap] for t in texts]
    if limit:
        ids, texts = ids[:limit], texts[:limit]
    out_bin = f"{outdir}/{kind}.bin"; out_ids = f"{outdir}/{kind}_ids.tsv"
    os.makedirs(outdir, exist_ok=True)
    done = prepare_output(out_bin, out_ids)
    pending = [(texts[i], ids[i]) for i in range(len(ids)) if ids[i] not in done]
    # length grouping: sort by length, chunk similar lengths together
    pending.sort(key=lambda p: len(p[0]))
    batches = []
    for i in range(0, len(pending), BATCH):
        chunk = pending[i:i+BATCH]
        batches.append(([p[0] for p in chunk], [p[1] for p in chunk]))
    print(f"{kind}: total={len(ids)} done={len(done)} pending={len(pending)} batches={len(batches)}", flush=True)
    writer = Writer(out_bin, out_ids)
    writer.written = len(done)
    writer.start()
    counter = [0]
    clock = threading.Lock()
    errors = []
    t0 = time.time()
    def next_batch():
        with clock:
            i = counter[0]; counter[0] += 1
        return batches[i] if i < len(batches) else None
    def worker(url, name):
        while True:
            b = next_batch()
            if b is None:
                return
            btexts, bids = b
            for attempt in range(4):
                try:
                    arr = embed_batch(url, btexts)
                    assert arr.shape == (len(btexts), DIMS), arr.shape
                    writer.put(bids, arr)
                    break
                except Exception as e:
                    if len(btexts) > 1 and attempt == 0:
                        # shrink batch on failure (e.g. server OOM/too-large)
                        mid = len(btexts) // 2
                        btexts, bids = btexts[:mid], bids[:mid]
                        rest = (btexts[mid:] if False else None)
                        # push remainder back as its own batch via direct embed below
                        try:
                            arr2 = embed_batch(url, b[0][mid:])
                            writer.put(b[1][mid:], arr2)
                        except Exception as e2:
                            errors.append(f"{name} remainder {e2}")
                        continue
                    time.sleep(5 * (attempt + 1))
                    if attempt == 3:
                        errors.append(f"{name} batch {bids[0]}: {e}")
            if free_gb(outdir) < 10:
                errors.append("disk < 10G free, stopping")
                with clock:
                    counter[0] = len(batches)
                return
    threads = [threading.Thread(target=worker, args=(CUDA_URL, "cuda"), daemon=True) for _ in range(4)]
    threads += [threading.Thread(target=worker, args=(CPU_URL, "cpu"), daemon=True)]
    for t in threads: t.start()
    last = len(done)
    while any(t.is_alive() for t in threads):
        time.sleep(60)
        with writer.lock:
            w = writer.written
        if w != last:
            dt = time.time() - t0
            rate = (w - last) / 60.0
            eta_h = (len(ids) - w) / max(rate, 0.01) / 3600
            print(f"{kind}: {w}/{len(ids)} rate={rate:.2f}/s eta={eta_h:.1f}h free={free_gb(outdir):.0f}G", flush=True)
            last = w
    for t in threads: t.join()
    writer.stop()
    print(f"{kind}: DONE written_total={writer.written} errors={errors[:5]}", flush=True)
    return errors

def main():
    src, outdir = sys.argv[1], sys.argv[2]
    limit = int(sys.argv[3]) if len(sys.argv) > 3 else 0
    os.makedirs(outdir, exist_ok=True)
    shutil.copy(f"{src}/qrels.tsv", f"{outdir}/qrels.tsv")
    shutil.copy(f"{src}/queries.tsv", f"{outdir}/queries.tsv")
    t0 = time.time()
    # queries first (small), then corpus
    run_kind(src, outdir, "query", f"{src}/queries.tsv", QPREFIX, 0, limit)
    errs = run_kind(src, outdir, "corpus", f"{src}/corpus.tsv", "", CHARCAP, limit)
    doc_ids, _ = load_tsv(f"{src}/corpus.tsv")
    q_ids, _ = load_tsv(f"{src}/queries.tsv")
    qrels = sum(1 for _ in open(f"{src}/qrels.tsv", encoding="utf-8"))
    meta = {"dims": DIMS, "n_corpus": len(doc_ids), "n_queries": len(q_ids), "qrels_rows": qrels,
            "source": src, "model": "embeddinggemma-2 Q4_K_XL GGUF via llama.cpp CUDA+CPU servers",
            "charcap": CHARCAP, "query_prefix": QPREFIX, "errors": errs[:10],
            "elapsed_s": round(time.time() - t0, 1)}
    json.dump(meta, open(f"{outdir}/meta.json", "w"), indent=1)
    print("META DONE", json.dumps(meta), flush=True)

if __name__ == "__main__":
    main()
