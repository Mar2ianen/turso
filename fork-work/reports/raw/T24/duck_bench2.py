import duckdb, os, time, resource, statistics
DB = "/srv/storage/research/work/dbstat-prod/bench1m/duck.db"
con = duckdb.connect(DB, read_only=True)
print("pragma_database_size:", con.execute("SELECT * FROM pragma_database_size()").fetchall())
cols = con.execute("SELECT * FROM pragma_storage_info('msgs') LIMIT 0").description
print("storage_info cols:", [c[0] for c in cols])
for q in [
    "SELECT count(*) FROM pragma_storage_info('msgs')",
    "SELECT segment_id, count(*) FROM pragma_storage_info('msgs') GROUP BY 1 ORDER BY 1 LIMIT 5",
]:
    times = []
    out = None
    for _ in range(7):
        t0 = time.perf_counter()
        out = con.execute(q).fetchall()
        times.append(time.perf_counter() - t0)
    print(f"{q[:50]}... median={statistics.median(times)*1000:.2f}ms out={out[:3]}")
print("maxrss_children_MiB:", resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024)
con.close()
