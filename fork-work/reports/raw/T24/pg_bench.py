import psycopg2, time, statistics, os
SOCK = "/srv/storage/research/work/dbstat-prod/pgsock"
con = psycopg2.connect(host=SOCK, port=55444, user="postgres", dbname="postgres")
cur = con.cursor()
cur.execute("SELECT 1 FROM pg_extension WHERE extname='pgstattuple'")
if cur.fetchone() is None:
    cur.execute("CREATE EXTENSION pgstattuple")
    con.commit()
cur.execute("SELECT to_regclass('msgs')")
exists = cur.fetchone()[0] is not None
n = 0
if exists:
    cur.execute("SELECT count(*) FROM msgs")
    n = cur.fetchone()[0]
if n == 0:
    print("generating rows...", flush=True)
    cur.execute("CREATE TABLE msgs(id bigint, v text)")
    cur.execute("INSERT INTO msgs SELECT g, 'row-' || g || '-' || repeat('x', 950) FROM generate_series(1,1200000) g")
    con.commit()
    cur.execute("CREATE INDEX mi ON msgs(v)")
    con.commit()
    print("generated")
else:
    print("existing rows:", n)

def bench(label, sql, reps=5):
    times = []
    out = None
    for _ in range(reps):
        t0 = time.perf_counter()
        cur.execute(sql)
        out = cur.fetchone()
        times.append(time.perf_counter() - t0)
    print(f"{label}: median={statistics.median(times):.3f}s min={min(times):.3f}s out={out}")

bench("pg_relation_size", "SELECT pg_relation_size('msgs'), pg_total_relation_size('msgs')")
bench("pgstattuple_approx", "SELECT table_len, approx_tuple_count, approx_free_space FROM pgstattuple_approx('msgs')")
bench("pgstattuple_exact", "SELECT table_len, tuple_count, dead_tuple_count, free_space FROM pgstattuple('msgs')")
cur.execute("SELECT pg_size_pretty(pg_relation_size('msgs'))")
print("relsize:", cur.fetchone())
con.close()
