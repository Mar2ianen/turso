\pset tuples_only on
\pset format unaligned
SELECT
  ('{"a":1,"a":2}'::jsonb)::text || '|' ||
  ('{"a":4,"aa":2,"b":1}'::jsonb)::text || '|' ||
  (('1.0'::jsonb = '1'::jsonb)::text) || '|' ||
  (( '[1,2]'::jsonb @> '[2,1]'::jsonb)::text) || '|' ||
  (( '[1]'::jsonb @> '[1,1]'::jsonb)::text) || '|' ||
  (( '{"a":{"b":1}}'::jsonb ? 'a')::text) || '|' ||
  (( '{"a":{"b":1}}'::jsonb ? 'b')::text) || '|' ||
  (( '{"n":null}'::jsonb -> 'n') IS NULL)::text || '|' ||
  (( '{"n":null}'::jsonb ->> 'n') IS NULL)::text || '|' ||
  (( '{}'::jsonb -> 'n') IS NULL)::text || '|' ||
  jsonb_set('{"a":1}'::jsonb, '{a}', '2'::jsonb)::text || '|' ||
  encode(jsonb_send('{"x":1}'::jsonb), 'hex');
