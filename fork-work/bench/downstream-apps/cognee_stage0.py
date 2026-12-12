#!/usr/bin/env python3
"""Cognee Stage 0 engine workload (T23): pyturso-only, no LLM.

Replicates the exact SQL shapes of Cognee v1.6.3's Turso adapters:
- graph: graph_node/graph_edge tables, bulk upserts, json_each IN
  subqueries, SELECT DISTINCT, GROUP BY ... ORDER BY count DESC LIMIT,
  one-query-per-hop neighborhood walks
- vector: (id TEXT PK, payload TEXT, vector F32_BLOB(384)) collection,
  vector32(?) inserts in a transaction, exact cosine top-15 search
  verified against a NumPy oracle for the first query

Deterministic: numpy seed 20261212. Output: one JSON line whose
checksum must be identical across engine arms.
"""

import json
import os
import sys

import numpy as np
import turso

DIM = 384
N_VECTORS = 5000
N_QUERIES = 200
N_NODES = 2000
N_EDGES = 6000


def vec_literal(vec) -> str:
    return json.dumps([float(x) for x in vec])


def main():
    db_path = os.environ["BENCH_DB"]
    parent = os.path.dirname(os.path.abspath(db_path))
    os.makedirs(parent, exist_ok=True)
    for suffix in ("", "-wal", "-shm", "-log"):
        try:
            os.remove(db_path + suffix)
        except OSError:
            pass
    conn = turso.connect(db_path, isolation_level=None)
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("PRAGMA synchronous=NORMAL")
    conn.execute("PRAGMA busy_timeout=120000")

    version = conn.execute("SELECT turso_version()").fetchone()[0]
    assert version, "turso_version() empty"

    rng = np.random.default_rng(20261212)
    vectors = rng.standard_normal((N_VECTORS, DIM), dtype=np.float64)
    vectors /= np.linalg.norm(vectors, axis=1, keepdims=True)
    queries = rng.standard_normal((N_QUERIES, DIM), dtype=np.float64)
    queries /= np.linalg.norm(queries, axis=1, keepdims=True)

    # --- vector collection (Cognee TursoVectorAdapter shape) ---
    conn.execute("BEGIN IMMEDIATE")
    conn.execute(
        f'CREATE TABLE "doc_embedding" (id TEXT PRIMARY KEY, payload TEXT, vector F32_BLOB({DIM}))'
    )
    insert_sql = 'INSERT INTO "doc_embedding" (id, payload, vector) VALUES (?, ?, vector32(?))'
    for i in range(N_VECTORS):
        conn.execute(
            insert_sql,
            (f"vec-{i}", json.dumps({"idx": i}), vec_literal(vectors[i])),
        )
    conn.execute("COMMIT")

    # Oracle check, first query.
    sims = vectors @ queries[0]
    oracle_top15 = set(np.argsort(-sims)[:15].tolist())
    rows = conn.execute(
        "SELECT id, vector_distance_cos(vector, vector32(?)) AS distance "
        f'FROM "doc_embedding" ORDER BY distance LIMIT 15',
        (vec_literal(queries[0]),),
    ).fetchall()
    sql_top15 = {int(r[0].split("-")[1]) for r in rows}
    assert sql_top15 == oracle_top15, (sql_top15, oracle_top15)

    vec_checksum = 0
    for q in range(N_QUERIES):
        rows = conn.execute(
            "SELECT id, vector_distance_cos(vector, vector32(?)) AS distance "
            'FROM "doc_embedding" ORDER BY distance LIMIT 15',
            (vec_literal(queries[q]),),
        ).fetchall()
        for r in rows:
            vec_checksum = (vec_checksum * 31 + int(r[0].split("-")[1])) % (2**63)

    # --- graph tables (Cognee Turso graph adapter shape) ---
    conn.execute("BEGIN IMMEDIATE")
    conn.execute(
        "CREATE TABLE graph_node (id TEXT PRIMARY KEY, name TEXT, type TEXT)"
    )
    conn.execute(
        "CREATE TABLE graph_edge (source_id TEXT, target_id TEXT, relationship_name TEXT, "
        "PRIMARY KEY (source_id, target_id, relationship_name))"
    )
    conn.execute("CREATE INDEX idx_edge_source ON graph_edge(source_id)")
    conn.execute("CREATE INDEX idx_edge_target ON graph_edge(target_id)")
    for i in range(N_NODES):
        conn.execute(
            "INSERT INTO graph_node (id, name, type) VALUES (?, ?, ?)",
            (f"node-{i}", f"name-{i % 500}", f"type-{i % 17}"),
        )
    erng = np.random.default_rng(777)
    edge_sql = (
        "INSERT INTO graph_edge (source_id, target_id, relationship_name) VALUES (?, ?, ?) "
        "ON CONFLICT(source_id, target_id, relationship_name) DO NOTHING"
    )
    for _ in range(N_EDGES):
        a = int(erng.integers(0, N_NODES))
        b = int(erng.integers(0, N_NODES))
        conn.execute(edge_sql, (f"node-{a}", f"node-{b}", f"rel-{int(erng.integers(0, 5))}"))
    conn.execute("COMMIT")

    graph_checksum = 0
    # json_each IN-subquery shape
    ids = [f"node-{i}" for i in range(0, N_NODES, 97)]
    rows = conn.execute(
        "SELECT count(*) FROM graph_node WHERE id IN (SELECT value FROM json_each(?))",
        (json.dumps(ids),),
    ).fetchall()
    graph_checksum += int(rows[0][0])
    # SELECT DISTINCT shape
    rows = conn.execute("SELECT DISTINCT type FROM graph_node").fetchall()
    graph_checksum += len(rows) * 1000
    # GROUP BY ... ORDER BY count DESC LIMIT shape
    rows = conn.execute(
        "SELECT target_id, count(*) AS c FROM graph_edge GROUP BY target_id "
        "ORDER BY c DESC LIMIT 10"
    ).fetchall()
    for r in rows:
        graph_checksum += int(r[1])
    # One-query-per-hop neighborhood walks, depth 2, 200 seeds.
    for s in range(200):
        frontier = {f"node-{(s * 37) % N_NODES}"}
        seen = set(frontier)
        for _depth in range(2):
            rows = conn.execute(
                "SELECT DISTINCT target_id FROM graph_edge "
                "WHERE source_id IN (SELECT value FROM json_each(?))",
                (json.dumps(sorted(frontier)),),
            ).fetchall()
            frontier = {r[0] for r in rows} - seen
            seen |= frontier
            if not frontier:
                break
        graph_checksum += len(seen)

    print(
        json.dumps(
            {
                "engine_version": version,
                "vectors": N_VECTORS,
                "queries": N_QUERIES,
                "vec_checksum": vec_checksum,
                "graph_checksum": graph_checksum,
            }
        )
    )


if __name__ == "__main__":
    main()
