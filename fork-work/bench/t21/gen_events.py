#!/usr/bin/env python3
"""Seeded synthetic log-event generator for the T21 observability suite.

Deterministic: same seed always produces the same event stream.
Emits rows as tuples ready for SQL generation by run_t21.py.
"""
import json
import random

BASE_TS = 1767225600  # 2026-01-01T00:00:00Z
SPAN_SECONDS = 7 * 24 * 3600

LEVELS = ["info", "warn", "error", "debug"]
LEVEL_WEIGHTS = [70, 20, 8, 2]

SERVICES = [f"svc-{i:02d}" for i in range(50)]
HOSTS = [f"host-{i:03d}" for i in range(200)]

TEMPLATES = [
    "request completed path=/api/users status=ok duration_ms={d}",
    "cache hit key=user:{u}",
    "db query slow shard={s} ms={d}",
    "connection pool size={d} active",
    "retrying upstream call attempt={d}",
    "job finished rows={d} elapsed_ms={d}",
    "quixotic failure in worker lane {d} token=quixotic",
    "health check ok uptime={d}",
    "rate limit approaching client={u}",
    "deploy marker version=1.{d}",
]


def generate(n: int, seed: int):
    rng = random.Random(seed)
    events = []
    step = SPAN_SECONDS / max(n, 1)
    for i in range(n):
        ts = BASE_TS + int(i * step + rng.uniform(0, step))
        level = rng.choices(LEVELS, weights=LEVEL_WEIGHTS)[0]
        service = rng.choice(SERVICES)
        host = rng.choice(HOSTS)
        user_id = rng.randrange(0, 5000)
        template = rng.choice(TEMPLATES)
        msg = template.format(d=rng.randrange(0, 10_000), u=user_id, s=rng.randrange(0, 16))
        status = rng.choices([200, 404, 500, 503], weights=[90, 5, 3, 2])[0]
        attrs = {
            "k8s": {"pod": f"{service}-{rng.randrange(0, 20)}"},
            "http": {"status": status},
            "duration_ms": rng.randrange(0, 5000),
        }
        events.append(
            {
                "id": i + 1,
                "ts": ts,
                "level": level,
                "service": service,
                "host": host,
                "user_id": user_id,
                "msg": msg,
                "attrs": json.dumps(attrs, separators=(",", ":")),
            }
        )
    return events


def sql_escape(value: str) -> str:
    return value.replace("'", "''")


def insert_statements(events, batch_size: int):
    """Yield multi-row INSERT statements (strings) for the events table."""
    for start in range(0, len(events), batch_size):
        chunk = events[start : start + batch_size]
        rows = ",\n".join(
            "({id},{ts},'{level}','{service}','{host}',{user_id},'{msg}','{attrs}')".format(
                id=e["id"],
                ts=e["ts"],
                level=sql_escape(e["level"]),
                service=sql_escape(e["service"]),
                host=sql_escape(e["host"]),
                user_id=e["user_id"],
                msg=sql_escape(e["msg"]),
                attrs=sql_escape(e["attrs"]),
            )
            for e in chunk
        )
        yield f"INSERT INTO events VALUES {rows};"


if __name__ == "__main__":
    import sys

    n = int(sys.argv[1]) if len(sys.argv) > 1 else 10
    seed = int(sys.argv[2]) if len(sys.argv) > 2 else 1729
    for e in generate(n, seed)[:3]:
        print(e)
