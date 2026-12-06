#!/usr/bin/env python3
"""Exploratory SQLite JSON/JSONB baseline; timings exclude construction."""
import json
import resource
import sqlite3
import time

print(json.dumps({"meta": "sqlite", "version": sqlite3.sqlite_version}))
conn = sqlite3.connect(":memory:")
conn.execute("create table d(j)")

for n in (4, 16, 128, 4096, 65536, 1_000_000):
    doc = "{" + ",".join(f'"k{i:08d}":{i}' for i in range(n)) + "}"
    target = f"$.k{n-1:08d}"
    reps = 100 if n >= 65536 else 1000
    for kind, expression in (("text", "?"), ("jsonb", "jsonb(?)")):
        conn.execute("delete from d")
        t0 = time.perf_counter()
        conn.execute(f"insert into d values({expression})", (doc,))
        build_ms = (time.perf_counter() - t0) * 1000
        query = """with recursive seq(i) as (
                     select 1 union all select i+1 from seq where i < ?
                   ) select sum(json_extract(d.j, ?)) from d, seq"""
        t0 = time.perf_counter()
        result = conn.execute(query, (reps, target)).fetchone()[0]
        elapsed = time.perf_counter() - t0
        size = conn.execute("select length(j) from d").fetchone()[0]
        print(json.dumps({
            "engine": "sqlite-python-json-extract", "storage": kind,
            "n": n, "repetitions": reps, "build_ms": round(build_ms, 6),
            "total_ms": round(elapsed * 1000, 6),
            "per_lookup_us": round(elapsed * 1e6 / reps, 6),
            "stored_bytes": size, "sum": result,
            "process_peak_rss_kib": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,
        }, sort_keys=True))

payload = {
    "update_id": 1001,
    "message": {
        "message_id": 12,
        "chat": {"id": -100123, "type": "supergroup"},
        "from": {"id": 42, "username": "synthetic_user"},
        "text": "hello from a synthetic benchmark",
    },
    "callback_query": {"id": "synthetic-callback", "data": "button:confirm"},
}
doc = json.dumps(payload, separators=(",", ":"))
query = """with recursive seq(i) as (
             select 1 union all select i+1 from seq where i < ?
           ) select sum(json_extract(d.j,'$.update_id') + json_extract(d.j,'$.message.chat.id')
             + length(json_extract(d.j,'$.message.from.username'))
             + length(json_extract(d.j,'$.message.text'))
             + length(json_extract(d.j,'$.callback_query.data'))) from d, seq"""
for kind, expression in (("text", "?"), ("jsonb", "jsonb(?)")):
    conn.execute("delete from d")
    conn.execute(f"insert into d values({expression})", (doc,))
    reps = 10_000
    t0 = time.perf_counter()
    result = conn.execute(query, (reps,)).fetchone()[0]
    elapsed = time.perf_counter() - t0
    print(json.dumps({
        "engine": "sqlite-python-json-extract", "storage": kind,
        "workload": "synthetic-telegram-multipath", "repetitions": reps,
        "total_ms": round(elapsed * 1000, 6),
        "per_document_us": round(elapsed * 1e6 / reps, 6),
        "json_bytes": len(doc.encode()), "sum": result,
        "process_peak_rss_kib": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,
    }, sort_keys=True))
