#!/usr/bin/env python3
"""Generate a transient PostgreSQL DO block for one pinned public corpus."""
import pathlib
import sys

PATHS = {
    "canada.json": ["features", "0", "properties", "name"],
    "citm_catalog.json": ["performances", "0", "eventId"],
}
source = pathlib.Path(sys.argv[1])
target = pathlib.Path(sys.argv[2])
name = source.name
path = PATHS[name]
document = source.read_text(encoding="utf-8")
delimiter = "$T20DOC$"
if delimiter in document:
    raise SystemExit("public corpus unexpectedly contains SQL dollar delimiter")
path_sql = "ARRAY[" + ",".join("'" + part.replace("'", "''") + "'" for part in path) + "]::text[]"
target.write_text(f"""DO $T20BENCH$
DECLARE
  doc_text text := {delimiter}{document}{delimiter};
  doc_json json;
  doc_jsonb jsonb;
  parts text[] := {path_sql};
  run_id integer;
  iter integer;
  repetitions integer := 20;
  value_text text;
  value_sum bigint;
  started timestamptz;
  build_ms double precision;
  query_ms double precision;
BEGIN
  started := clock_timestamp();
  doc_json := doc_text::json;
  build_ms := extract(epoch FROM clock_timestamp() - started) * 1000.0;
  RAISE NOTICE 'PG_PUBLIC corpus={name} storage=json build_ms=% stored_bytes=%', round(build_ms::numeric, 3), octet_length(doc_json::text);
  started := clock_timestamp();
  doc_jsonb := doc_text::jsonb;
  build_ms := extract(epoch FROM clock_timestamp() - started) * 1000.0;
  RAISE NOTICE 'PG_PUBLIC corpus={name} storage=jsonb build_ms=% stored_bytes=%', round(build_ms::numeric, 3), pg_column_size(doc_jsonb);
  FOR run_id IN 0..4 LOOP
    value_sum := 0;
    started := clock_timestamp();
    FOR iter IN 1..repetitions LOOP
      value_text := doc_json #>> parts;
      value_sum := value_sum + length(value_text);
    END LOOP;
    query_ms := extract(epoch FROM clock_timestamp() - started) * 1000.0;
    RAISE NOTICE 'PG_PUBLIC corpus={name} storage=json run=% repeats=% total_ms=% per_lookup_us=% sum=%', run_id, repetitions, round(query_ms::numeric, 3), round((query_ms*1000.0/repetitions)::numeric, 3), value_sum;

    value_sum := 0;
    started := clock_timestamp();
    FOR iter IN 1..repetitions LOOP
      value_text := doc_jsonb #>> parts;
      value_sum := value_sum + length(value_text);
    END LOOP;
    query_ms := extract(epoch FROM clock_timestamp() - started) * 1000.0;
    RAISE NOTICE 'PG_PUBLIC corpus={name} storage=jsonb run=% repeats=% total_ms=% per_lookup_us=% sum=%', run_id, repetitions, round(query_ms::numeric, 3), round((query_ms*1000.0/repetitions)::numeric, 3), value_sum;
  END LOOP;
END
$T20BENCH$;
""", encoding="utf-8")
