#!/usr/bin/env python3
"""Repeated SQLite TEXT/JSONB extraction from selected public corpus paths."""
import json
import resource
import sqlite3
import sys
import time

paths = {
    "canada.json": "$.features[0].properties.name",
    "citm_catalog.json": "$.performances[0].eventId",
}
for filename in sys.argv[1:]:
    name = filename.rsplit("/", 1)[-1]
    path = paths[name]
    doc = open(filename, "r", encoding="utf-8").read()
    conn = sqlite3.connect(":memory:")
    conn.execute("create table d(j)")
    for kind, expression in (("text", "?"), ("jsonb", "jsonb(?)")):
        conn.execute("delete from d")
        t0 = time.perf_counter()
        conn.execute(f"insert into d values({expression})", (doc,))
        build_ms = (time.perf_counter() - t0) * 1000
        stored_bytes = conn.execute("select length(cast(j as blob)) from d").fetchone()[0]
        for run in range(5):
            repetitions = 20
            query = f"""with recursive seq(i) as (
                         select 1 union all select i+1 from seq where i < {repetitions}
                       ) select sum(length(json_extract(d.j, ?))) from d, seq"""
            t0 = time.perf_counter()
            result = conn.execute(query, (path,)).fetchone()[0]
            elapsed = time.perf_counter() - t0
            print(json.dumps({
                "engine": "sqlite", "version": sqlite3.sqlite_version,
                "corpus": name, "storage": kind, "run": run,
                "repetitions": repetitions, "path": path,
                "build_ms": round(build_ms, 6),
                "query_ms": round(elapsed * 1000, 6),
                "per_lookup_us": round(elapsed * 1e6 / repetitions, 6),
                "input_bytes": len(doc.encode()), "stored_bytes": stored_bytes,
                "sum": result,
                "process_peak_rss_kib": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,
            }, sort_keys=True))
