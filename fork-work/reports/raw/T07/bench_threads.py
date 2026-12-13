import sys, time, os
import numpy as np
from concurrent.futures import ThreadPoolExecutor
sys.path.insert(0, "/srv/storage/research/work")
from embed_lib import load_tsv, embed_batch, tokenize_count

SRC = "/srv/storage/research/work/miracl-ru250k/corpus.tsv"
_, texts_all = load_tsv(SRC)
TEXTS = [t[:1200] for t in texts_all[:256]]
TOKFILE = "/srv/storage/research/work/logs/sample256-tokens.txt"

def total_tokens():
    if os.path.exists(TOKFILE):
        return int(open(TOKFILE).read())
    n = sum(tokenize_count(t) for t in TEXTS)
    open(TOKFILE, "w").write(str(n))
    return n

def bench(label, jobs):
    """jobs: list of (url, texts_slice, workers). Runs concurrently if >1."""
    tok = total_tokens()
    t0 = time.time()
    def run_one(url, ts, w):
        batches = [ts[i:i+16] for i in range(0, len(ts), 16)]
        if w == 1:
            return [embed_batch(url, b) for b in batches]
        with ThreadPoolExecutor(max_workers=w) as ex:
            return list(ex.map(lambda b: embed_batch(url, b), batches))
    if len(jobs) == 1:
        run_one(*jobs[0])
    else:
        with ThreadPoolExecutor(max_workers=len(jobs)) as ex:
            list(ex.map(lambda j: run_one(*j), jobs))
    dt = time.time() - t0
    print(f"{label}: 256 docs in {dt:.1f}s -> {256/dt:.2f} docs/s, {tok/dt:.0f} tokens/s (tokens={tok})", flush=True)

mode = sys.argv[1]
CPU = "http://127.0.0.1:18082/embeddings"
CPU2 = "http://127.0.0.1:18083/embeddings"
CUDA = "http://127.0.0.1:18081/embeddings"
if mode == "tokens":
    print("tokens256 =", total_tokens())
elif mode == "cpu":
    bench(f"CPU-{sys.argv[2]}t", [(CPU, TEXTS, 1)])
elif mode == "cuda":
    bench("CUDA-only", [(CUDA, TEXTS, 4)])
elif mode == "twoworker":
    bench("2xCPU-workers(t3+t3)", [(CPU, TEXTS[::2], 1), (CPU2, TEXTS[1::2], 1)])
elif mode == "cpupluscuda":
    bench("CPU+CUDA", [(CUDA, TEXTS[::2], 4), (CPU, TEXTS[1::2], 1)])
