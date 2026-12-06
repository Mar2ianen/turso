\pset tuples_only on
\pset format unaligned
\pset fieldsep '|'
\pset footer off

SELECT 'duplicate_keys', ('{"a":1,"a":2}'::jsonb)::text;
SELECT 'object_key_order', ('{"aa":1,"b":2,"a":3,"é":4}'::jsonb)::text;
SELECT 'number_integral_normalization', ('1.0'::jsonb)::text || '|' || ('1e3'::jsonb)::text || '|' || ('-0.00'::jsonb)::text;
SELECT 'number_exact_integer', ('9007199254740993'::jsonb)::text || '|' || (('9007199254740993'::jsonb = '9007199254740992'::jsonb)::text);
SELECT 'number_large_exponent', ('1e400'::jsonb)::text || '|' || (('1e400'::jsonb = '10e399'::jsonb)::text);
SELECT 'numeric_equal', (('1.0'::jsonb = '1'::jsonb)::text) || '|' || (('-0'::jsonb = '0.000'::jsonb)::text);
SELECT 'array_containment', (( '[1,2]'::jsonb @> '[2,1]'::jsonb)::text) || '|' || (( '[1]'::jsonb @> '[1,1]'::jsonb)::text) || '|' || (( '[1,2]'::jsonb @> '[[1,2]]'::jsonb)::text);
SELECT 'existence_object', (( '{"a":1,"b":2}'::jsonb ? 'a')::text) || '|' || (( '{"a":1,"b":2}'::jsonb ? 'z')::text) || '|' || (( '{"a":1,"b":2}'::jsonb ?| ARRAY['z','b'])::text) || '|' || (( '{"a":1,"b":2}'::jsonb ?& ARRAY['a','b'])::text);
SELECT 'existence_array', (( '["a",{"b":1}]'::jsonb ? 'a')::text) || '|' || (( '["a",{"b":1}]'::jsonb ? 'b')::text) || '|' || (( '["a",{"b":1}]'::jsonb ?| ARRAY['b','a'])::text);
SELECT 'nested_existence', (( '{"a":{"b":1}}'::jsonb ? 'b')::text) || '|' || (( '{"a":{"b":1}}'::jsonb @> '{"a":{"b":1}}'::jsonb)::text);
SELECT 'null_missing', (( '{"n":null}'::jsonb -> 'n') IS NULL)::text || '|' || (( '{"n":null}'::jsonb ->> 'n') IS NULL)::text || '|' || (( '{}'::jsonb -> 'n') IS NULL)::text || '|' || (( '{"n":null}'::jsonb -> 'n') = 'null'::jsonb)::text;
SELECT 'path_extract', ('{"a":[{"b":7}]}'::jsonb #> '{a,0,b}')::text || '|' || coalesce(('{"a":[{"b":7}]}'::jsonb #>> '{a,0,b}'), '<SQL-NULL>');
SELECT 'mutation_set', jsonb_set('{"a":1}'::jsonb, '{a}', '2'::jsonb)::text || '|' || jsonb_set('{"a":1}'::jsonb, '{b}', '2'::jsonb)::text || '|' || jsonb_set('{"a":1}'::jsonb, '{b}', '2'::jsonb, true)::text;
SELECT 'mutation_delete_concat', ('{"a":1,"b":2}'::jsonb - 'a')::text || '|' || ('{"a":1}'::jsonb || '{"a":2,"b":3}'::jsonb)::text;
SELECT 'unicode_distinction', (('"é"'::jsonb = '"é"'::jsonb)::text) || '|' || (('"é"'::jsonb)::text) || '|' || (('"é"'::jsonb)::text);
SELECT 'wire_send_v1', encode(jsonb_send('{"x":1}'::jsonb), 'hex');
