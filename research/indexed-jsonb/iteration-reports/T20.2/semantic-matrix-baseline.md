# Семантические матрицы T20

Проверки разделены по фронтендам. Основной read-only SQL matrix выполнялся на локальном PostgreSQL 17.6; выбранные проверки повторены на PostgreSQL 19.0 во временном контейнере без подключённых томов. Это ограниченные runtime probes, а не полный differential suite. Ссылки на документацию описывают актуальные PostgreSQL semantics.

## SQLite JSON / JSONB в текущем Turso core

| Поведение | Наблюдение / реализация | Статус |
|---|---|---|
| Хранение JSONB | SQLite-compatible бинарная кодировка; JSONB зарегистрирован как binary `jsonb()` поверх BLOB | Подтверждено source и byte fixtures |
| Объект | Последовательные пары key/value; нет directory с offsets | Подтверждено `core/json/jsonb.rs` |
| Поиск ключа | `find_object_member` сканирует членов контейнера | Подтверждено source |
| Повторяющиеся ключи | Низкоуровневый поиск возвращает первое совпадение; фактическое поведение зависит от JSONB input и операции | Проверен binary fixture `{"a":1,"a":2}`; нужна полная differential матрица |
| Массив | Последовательный scan элементов, включая поиск по индексу | Подтверждено source; формат не имеет array offset table |
| Путь | По контейнерам проходит до совпадения; объектные сегменты линейны | Выведено из реализации; не эквивалентно PostgreSQL operator semantics |
| Изменение | `jsonb_set`/edit строит обновлённый документ; splice/rewrite может быть O(document bytes) | Подтверждено source; полный mutation benchmark не выполнен |
| Кеш | `JsonCacheCell`: ограниченные кеши документов и путей (по 4 записи), без per-container directory | Подтверждено `core/json/cache.rs` |
| NULL / missing / equality / containment | Не переносить автоматически PostgreSQL трактовки: это отдельные SQLite-функции и core пути | Полный SQL differential набор не выполнен |

SQLite-compatible fixtures от текущего Turso: `sqlite-jsonb-fixtures.jsonl`, `.hex`. Они фиксируют бинарные байты, но не заменяют проверки всех семантик SQLite.

## PostgreSQL-compatible frontend

| Поведение | Наблюдение | Статус |
|---|---|---|
| Duplicate object keys | При нормализации `jsonb` сохраняется последнее значение | PG 17.6 SELECT matrix; соответствует документации |
| Object normalization/order | Пробелы и порядок исходного объекта не сохраняются; при отображении ключи упорядочены по длине, затем байтам | PG 17.6 runtime; правило сравнения из docs |
| Numeric | `1.0 = 1` для jsonb numeric | PG 17.6 runtime |
| Array containment | Порядок и multiplicity не являются условием containment (`[1,2] @> [2,1]`, `[1] @> [1,1]`) | PG 17.6 runtime |
| Existence `?` | Проверяется верхний уровень: объектный ключ или строковый элемент массива; вложенное наличие напрямую не рекурсивно | Документация; не весь набор повторён runtime |
| Extraction | Отсутствующий путь даёт SQL NULL; JSON `null` при `->` остаётся JSON value, `->>` даёт SQL NULL | PG 17.6 runtime |
| Mutation | `jsonb_set` добавляет/заменяет путь в проверенном случае | PG 17.6 runtime, один кейс |
| Wire format | PostgreSQL binary send/receive использует version byte 1 + JSON text, не внутренние disk bytes | PostgreSQL source `jsonb_send`/`jsonb_recv` |
| Frontend implementation | Текущие операторы работают с текстовым JSON: валидируют/сканируют вход; дубликаты в `json_field_span` разрешаются последним совпадением | Source review `postgres/frontend/functions.rs` |
| Native indexed representation | JSONB OID 3802 сейчас помечен `Support::NotRegistered(Plain("jsonb"))`; полноценного native binary PostgreSQL datum здесь нет | Source review |

Фактические запросы и результаты: `postgresql-17.6-semantics.txt`, `postgresql-19.0-semantics.txt` и SQL в `harness/postgres19_semantics.sql`. Проверенные случаи duplicate keys, object output order, numeric equality, array containment, existence, null/missing, mutation и wire output совпали между PG 17.6 и 19.0. Это не исчерпывает operator compatibility. Семантические описания: [PostgreSQL JSON functions and operators](https://www.postgresql.org/docs/current/functions-json.html), [PostgreSQL JSON types](https://www.postgresql.org/docs/current/datatype-json.html), [PostgreSQL jsonb wire routines](https://github.com/postgres/postgres/blob/master/src/backend/utils/adt/jsonb.c).

## Ограничения проверки

- PostgreSQL 19.0 запущен во временном контейнере для ограниченного read-only matrix и benchmark; это не полная runtime differential matrix.
- Не выполнен полный differential fuzzing между SQLite, PostgreSQL, serde_json и обоими Turso frontend.
- Не проверены исчерпывающе числовая точность/границы, глубина, Unicode normalization, ошибка/NULL для всех operators, collation-sensitive ordering, ограничения размера и transaction-level cache invalidation.
