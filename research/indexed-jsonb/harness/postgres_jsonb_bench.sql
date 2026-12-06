-- Read-only with respect to persistent tables: all values live in a DO block.
DO $bench$
DECLARE
  n integer;
  repetitions integer;
  j integer;
  doc jsonb;
  target text;
  value_sum bigint;
  build_start timestamptz;
  lookup_start timestamptz;
  build_ms double precision;
  lookup_ms double precision;
BEGIN
  FOREACH n IN ARRAY ARRAY[4, 16, 128, 4096, 65536, 1000000] LOOP
    repetitions := CASE WHEN n >= 65536 THEN 100 ELSE 1000 END;
    target := 'k' || lpad((n - 1)::text, 8, '0');
    build_start := clock_timestamp();
    SELECT jsonb_object_agg('k' || lpad(g.i::text, 8, '0'), g.i)
      INTO doc
      FROM generate_series(0, n - 1) AS g(i);
    build_ms := extract(epoch FROM clock_timestamp() - build_start) * 1000.0;

    value_sum := 0;
    lookup_start := clock_timestamp();
    FOR j IN 1..repetitions LOOP
      value_sum := value_sum + (doc ->> target)::bigint;
    END LOOP;
    lookup_ms := extract(epoch FROM clock_timestamp() - lookup_start) * 1000.0;
    RAISE NOTICE 'PG_JSONB n=% repeats=% build_ms=% total_lookup_ms=% per_lookup_us=% sum=%',
      n, repetitions, round(build_ms::numeric, 3), round(lookup_ms::numeric, 3),
      round((lookup_ms * 1000.0 / repetitions)::numeric, 3), value_sum;
  END LOOP;
END
$bench$;

DO $telegram$
DECLARE
  doc jsonb := '{"update_id":1001,"message":{"message_id":12,"chat":{"id":-100123,"type":"supergroup"},"from":{"id":42,"username":"synthetic_user"},"text":"hello from a synthetic benchmark"},"callback_query":{"id":"synthetic-callback","data":"button:confirm"}}'::jsonb;
  j integer;
  repetitions integer := 10000;
  value_sum bigint := 0;
  lookup_start timestamptz;
  lookup_ms double precision;
BEGIN
  lookup_start := clock_timestamp();
  FOR j IN 1..repetitions LOOP
    value_sum := value_sum
      + (doc ->> 'update_id')::bigint
      + (doc #>> '{message,chat,id}')::bigint
      + length(doc #>> '{message,from,username}')
      + length(doc #>> '{message,text}')
      + length(doc #>> '{callback_query,data}');
  END LOOP;
  lookup_ms := extract(epoch FROM clock_timestamp() - lookup_start) * 1000.0;
  RAISE NOTICE 'PG_JSONB workload=synthetic-telegram-multipath repeats=% total_lookup_ms=% per_document_us=% sum=%',
    repetitions, round(lookup_ms::numeric, 3),
    round((lookup_ms * 1000.0 / repetitions)::numeric, 3), value_sum;
END
$telegram$;
