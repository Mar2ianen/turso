#!/usr/bin/env python3
"""T21 observability suite runner (slice 1).

Workload: seeded synthetic log events (gen_events.py), ingested into
variant schemas A (plain+(ts)), B (+(level,ts)), C (+FTS), D (+JSON
expression index) on Turso (CLI subprocess) and SQLite (python sqlite3,
FTS5 external-content for variant C). Records ingest wall time, child
peak RSS (sampled from /proc/<pid>/status VmHWM), database size, and
fixed queries Q1..Q5 (mean wall over reps; method noted per engine:
turso = CLI script amortized over reps in one process, sqlite =
in-process statement timing).

Output: one JSON line per run appended to --out (default
fork-work/reports/raw/T21/<engine>-t21-s<scale>-seed<seed>.jsonl),
following the lab telemetry contract shape (run_key, result, telemetry).
"""
import argparse
import hashlib
import json
import os
import statistics
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gen_events  # noqa: E402

TURSODB = os.environ.get(
    "TURSODB", "/home/arch/turso-work/.shared-target/debug/tursodb"
)
PIN = "0a340583eabbfeaea1f64c63290f85ec62b64173"
BASE_TS = gen_events.BASE_TS


def schema_sql(engine: str, variant: str) -> list[str]:
    stmts = [
        "CREATE TABLE events(id INTEGER PRIMARY KEY, ts INTEGER, level TEXT, "
        "service TEXT, host TEXT, user_id INTEGER, msg TEXT, attrs TEXT);",
        "CREATE INDEX idx_ts ON events(ts);",
    ]
    if variant in ("B", "C", "D"):
        stmts.append("CREATE INDEX idx_level_ts ON events(level, ts);")
    if variant == "C":
        if engine == "turso":
            stmts.append("CREATE INDEX ev_fts ON events USING fts(msg);")
        else:
            stmts.append(
                "CREATE VIRTUAL TABLE events_fts USING fts5(msg, content='events', content_rowid='id');"
            )
            stmts.append(
                "CREATE TRIGGER ev_ai AFTER INSERT ON events BEGIN "
                "INSERT INTO events_fts(rowid, msg) VALUES (new.id, new.msg); END;"
            )
            stmts.append(
                "CREATE TRIGGER ev_ad AFTER DELETE ON events BEGIN "
                "INSERT INTO events_fts(events_fts, rowid, msg) VALUES('delete', old.id, old.msg); END;"
            )
            stmts.append(
                "CREATE TRIGGER ev_au AFTER UPDATE ON events BEGIN "
                "INSERT INTO events_fts(events_fts, rowid, msg) VALUES('delete', old.id, old.msg); "
                "INSERT INTO events_fts(rowid, msg) VALUES (new.id, new.msg); END;"
            )
    if variant == "D":
        stmts.append(
            "CREATE INDEX idx_status_ts ON events((json_extract(attrs,'$.http.status')), ts);"
        )
    return stmts


def queries_sql(engine: str) -> dict[str, str]:
    t0 = BASE_TS + 86400
    t1 = t0 + 86400
    if engine == "turso":
        q2 = (
            "SELECT rowid FROM events WHERE fts_match(msg, 'quixotic') "
            f"AND ts >= {t0} ORDER BY fts_score(msg, 'quixotic') DESC LIMIT 100;"
        )
    else:
        q2 = (
            "SELECT rowid FROM events_fts WHERE events_fts MATCH 'quixotic' "
            f"AND rowid IN (SELECT id FROM events WHERE ts >= {t0}) ORDER BY rank LIMIT 100;"
        )
    return {
        "Q1_range": f"SELECT id FROM events WHERE level='error' AND ts BETWEEN {t0} AND {t1} ORDER BY ts DESC LIMIT 100;",
        "Q2_fts": q2,
        "Q3_group_service": "SELECT service, COUNT(*), SUM(json_extract(attrs,'$.http.status')>=500) FROM events GROUP BY service;",
        "Q4_group_user_top": "SELECT user_id, COUNT(*) AS c FROM events GROUP BY user_id ORDER BY c DESC LIMIT 10;",
        "Q5_json_status": f"SELECT COUNT(*) FROM events WHERE json_extract(attrs,'$.http.status')=500 AND ts BETWEEN {t0} AND {t1};",
    }


class VmHwmSampler(threading.Thread):
    def __init__(self, pid):
        super().__init__(daemon=True)
        self.pid = pid
        self.peak_kib = 0
        self._stop = threading.Event()

    def run(self):
        while not self._stop.is_set():
            try:
                with open(f"/proc/{self.pid}/status") as fh:
                    for line in fh:
                        if line.startswith("VmHWM:"):
                            self.peak_kib = max(self.peak_kib, int(line.split()[1]))
                            break
            except (FileNotFoundError, ProcessLookupError):
                return
            time.sleep(0.05)

    def stop(self):
        self._stop.set()
        self.join(timeout=2)
        return self.peak_kib


def run_turso_script(db_path: str, script: str, extra_args=()):
    cmd = [TURSODB, db_path, *extra_args]
    proc = subprocess.Popen(
        cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, text=True,
    )
    sampler = VmHwmSampler(proc.pid)
    sampler.start()
    start = time.perf_counter()
    try:
        out, err = proc.communicate(script, timeout=3600)
    finally:
        peak = sampler.stop()
    elapsed = time.perf_counter() - start
    return elapsed, peak, proc.returncode, out, err


def measure_turso(db_path, queries, reps, variant):
    queries = {k: v for k, v in queries.items() if variant == "C" or not k.startswith("Q2")}
    per_query = {name: [] for name in queries}
    eqp = {}
    for name, sql in queries.items():
        script = f"EXPLAIN QUERY PLAN {sql}\n"
        _, _, rc, out, err = run_turso_script(
            db_path, script, ("--experimental-index-method",)
        )
        eqp[name] = [ln for ln in out.splitlines() if "QUERY PLAN" not in ln][:6]
        batch = (sql + "\n") * reps
        elapsed, _, rc, out, err = run_turso_script(
            db_path, batch, ("--experimental-index-method",)
        )
        if rc != 0:
            per_query[name] = [None]
            eqp[name] = eqp[name] + [f"rc={rc}", err.strip()[:200]]
        else:
            startup = 0.05  # CLI startup estimate; labeled amortized
            per_query[name] = [max(elapsed - startup, 0.0) / reps * 1000.0]
    return per_query, eqp


def measure_sqlite(db_path, queries, reps, variant):
    queries = {k: v for k, v in queries.items() if variant == "C" or not k.startswith("Q2")}
    import sqlite3

    conn = sqlite3.connect(db_path)
    per_query = {}
    eqp = {}
    for name, sql in queries.items():
        rows = conn.execute(f"EXPLAIN QUERY PLAN {sql}").fetchall()
        eqp[name] = [str(r) for r in rows[:6]]
        times = []
        for _ in range(reps):
            start = time.perf_counter()
            conn.execute(sql).fetchall()
            times.append((time.perf_counter() - start) * 1000.0)
        per_query[name] = [statistics.median(times)]
    conn.close()
    return per_query, eqp


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--engine", required=True, choices=["turso", "sqlite"])
    ap.add_argument("--scale", type=int, default=100000)
    ap.add_argument("--seed", type=int, default=1729)
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--variants", default="A,C")
    ap.add_argument("--batch-size", type=int, default=500)
    ap.add_argument("--out", default=None)
    ap.add_argument("--workdir", default="/tmp/opencode/t21")
    args = ap.parse_args()

    os.makedirs(args.workdir, exist_ok=True)
    os.makedirs(os.path.dirname(os.path.abspath(args.out)) if args.out else ".", exist_ok=True)
    out_path = args.out or os.path.join(
        os.path.dirname(os.path.abspath(__file__)),
        "..", "..", "reports", "raw", "T21",
        f"{args.engine}-t21-s{args.scale}-seed{args.seed}.jsonl",
    )
    events = gen_events.generate(args.scale, args.seed)
    queries = queries_sql(args.engine)
    harness_sha = hashlib.sha256(
        open(os.path.abspath(__file__), "rb").read()
    ).hexdigest()[:12]

    for variant in [v.strip() for v in args.variants.split(",") if v.strip()]:
        db_path = os.path.join(
            args.workdir, f"{args.engine}-{variant}-s{args.scale}-seed{args.seed}.db"
        )
        for suffix in ("", "-wal", "-shm"):
            try:
                os.remove(db_path + suffix)
            except FileNotFoundError:
                pass
        schema = schema_sql(args.engine, variant)
        ingest = "\n".join(schema) + "\nBEGIN;\n" + "\n".join(
            gen_events.insert_statements(events, args.batch_size)
        ) + "\nCOMMIT;\n"
        peak_kib = None
        if args.engine == "turso":
            elapsed, peak_kib, rc, out, err = run_turso_script(
                db_path, ingest, ("--experimental-index-method",)
            )
            db_bytes = os.path.getsize(db_path) if os.path.exists(db_path) else 0
            per_query, eqp = measure_turso(db_path, queries, args.reps, variant)
            method = "cli-script-amortized"
        else:
            import sqlite3

            start = time.perf_counter()
            conn = sqlite3.connect(db_path)
            conn.executescript(ingest)
            conn.close()
            elapsed = time.perf_counter() - start
            rc = 0
            err = ""
            db_bytes = os.path.getsize(db_path) if os.path.exists(db_path) else 0
            per_query, eqp = measure_sqlite(db_path, queries, args.reps, variant)
            method = "in-process"
        run_key = f"{args.engine}|t21-{variant.lower()}|s{args.scale}|seed{args.seed}|{PIN[:12]}|harness-{harness_sha}"
        rec = {
            "run_key": run_key,
            "engine": args.engine,
            "variant": variant,
            "scale": args.scale,
            "seed": args.seed,
            "batch_size": args.batch_size,
            "pin": PIN,
            "result": {
                "ingest_seconds": round(elapsed, 3),
                "ingest_rows_per_s": round(args.scale / elapsed) if elapsed > 0 else None,
                "db_bytes": db_bytes,
                "ingest_exit": rc,
                "ingest_stderr_tail": err.strip().splitlines()[-2:] if err else [],
                "queries_ms_mean": {
                    k: (round(v[0], 3) if v and v[0] is not None else None)
                    for k, v in per_query.items()
                },
                "queries_ms_method": method,
                "eqp": eqp,
            },
            "telemetry": {"child_peak_vm_hwm_kib": peak_kib},
            "host": {"platform": sys.platform, "python": sys.version.split()[0]},
        }
        with open(out_path, "a") as fh:
            fh.write(json.dumps(rec) + "\n")
        print(json.dumps({k: rec[k] for k in ("run_key", "result", "telemetry")}, indent=1)[:1200])


if __name__ == "__main__":
    main()
