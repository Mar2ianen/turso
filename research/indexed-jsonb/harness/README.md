# T20 benchmark harness

`src/bin/sqlite_jsonb_ref.rs` prints binary fixtures from Turso `jsonb()`. `src/bin/sqlite_jsonb_bench.rs` compares repeated last-key extraction over TEXT and `jsonb()` values.

`sqlite_json_bench.py` runs the same synthetic extraction shape with Python `sqlite3` (SQLite 3.45+ JSONB needed). `postgres_jsonb_bench.sql` uses only transient PL/pgSQL variables and reports flat-object and nested payload lookups. `postgres19_semantics.sql` prints a selected operator/null/wire behavior matrix.

`src/bin/public_json_bench.rs` runs 5 × 20 extraction probes on the two pinned files in `corpora/public/`; `sqlite_public_json_bench.py` runs the SQLite counterpart. `generate_postgres_public_sql.py INPUT OUTPUT.sql` creates a transient PostgreSQL benchmark block for either public corpus.

The saved `Cargo.toml` used the isolated PC checkout path and is not portable. To retarget it safely, run `./prepare.sh /path/to/clean/turso-checkout`; the script verifies the exact upstream SHA before writing a local-path manifest. Then use `cargo run --release --offline --bin sqlite_jsonb_ref` and `cargo run --release --offline --bin sqlite_jsonb_bench`. Run the SQLite probe with `python3 sqlite_json_bench.py` and the PostgreSQL scripts with `psql -X -v ON_ERROR_STOP=1 -f ...`. Do not modify the source checkout for these harness runs.
