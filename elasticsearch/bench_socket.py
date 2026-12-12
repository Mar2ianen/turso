import http.client, json, statistics, subprocess, time, os, random, signal, sys
port = 19200
db = "/tmp/opencode/es-bench.db"
for s in ("", "-wal", "-shm"):
    try: os.remove(db+s)
    except OSError: pass
proc = subprocess.Popen(["/home/arch/turso-work/.shared-target/release/tursodb-search-http",
                         "--bind", f"127.0.0.1:{port}", "--db", db],
                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
def req(method, path, body=None):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    c.request(method, path, body=body, headers={"Content-Type": "application/json"})
    r = c.getresponse(); data = r.read(); c.close()
    return r.status, json.loads(data) if data else {}
try:
    for _ in range(50):
        try:
            s, r = req("PUT", "/docs", json.dumps({"mappings":{"properties":{"title":{"type":"text"},"n":{"type":"long"}}}}))
            break
        except OSError:
            time.sleep(0.1)
    assert s == 200, (s, r)
    # bulk 5000 docs in 10 requests of 500
    rng = random.Random(42)
    words = ["turso","database","engine","storage","search","vector","index","query","document","result"]
    lines = []
    for i in range(5000):
        lines.append(json.dumps({"index":{"_id":str(i)}}))
        lines.append(json.dumps({"title":" ".join(rng.choice(words) for _ in range(20)), "n": i}))
    ndjson = "\n".join(lines) + "\n"
    t0 = time.time()
    chunks = ndjson.splitlines(True)
    for c in range(10):
        body = "".join(chunks[c*1000:(c+1)*1000])
        s, r = req("POST", "/docs/_bulk", body)
        assert s == 200 and r["errors"] is False, (s, r)
    bulk_s = time.time() - t0
    # 100 match searches
    times = []
    for q in range(100):
        term = words[q % len(words)]
        t0 = time.time()
        s, r = req("POST", "/docs/_search", json.dumps({"query":{"match":{"title":term}},"size":10}))
        times.append((time.time()-t0)*1000)
        assert s == 200 and r["hits"]["total"]["value"] > 0
    times.sort()
    print(json.dumps({
        "bulk_docs": 5000, "bulk_requests": 10, "bulk_wall_s": round(bulk_s,3),
        "bulk_docs_per_s": round(5000/bulk_s,1),
        "search_reps": 100, "search_p50_ms": round(statistics.median(times),3),
        "search_p95_ms": round(times[int(0.95*len(times))-1],3),
        "search_min_ms": round(times[0],3), "search_max_ms": round(times[-1],3),
        "db_bytes": os.path.getsize(db),
    }))
finally:
    proc.send_signal(signal.SIGTERM)
    proc.wait(timeout=10)
