# RFC: собственный индексированный JSONB для PostgreSQL frontend

**Статус:** исследовательское предложение, не интегрировано. **База:** чистый upstream Turso `ca7c4b4d8751d6528b57f4c1ed62b4fc3223bfc8`. **Решение:** не запрашивается. Любой постоянный формат требует отдельного ручного ревью.

## Проблема и границы

Текущий SQLite JSONB — компактная последовательная кодировка. Поиск поля объекта и доступ к элементу массива сканируют содержимое контейнера. PostgreSQL-compatible frontend на проверенной версии оперирует текстовым JSON для исследованных операторов и не имеет собственного native PostgreSQL JSONB datum. Повторно использовать SQLite-представление как PostgreSQL JSONB нельзя: семантика различается, а линейный поиск останется.

Предложение: общий структурный слой значений, но два независимых semantic adapters и отдельные storage codecs. SQLite adapter и публичные байты SQLite JSONB остаются без изменений. Необязательный индексированный codec относится только к PostgreSQL frontend.

## Семантические слои

1. **Парсер и структура:** проверяет UTF-8, escapes, числа и глубину; предоставляет borrowed spans и обход контейнеров.
2. **SQLite adapter:** сохраняет SQLite JSON/JSONB поведение, включая duplicate keys, JSON null и path semantics. Существующая кодировка остаётся прежней.
3. **PostgreSQL adapter:** явно реализует last-key-wins, numeric/equality/order/containment/existence/path/mutation правила PostgreSQL.
4. **Storage codec:** необязательное версионированное внутреннее представление, поначалу только экспериментальное.
5. **Wire adapter:** PostgreSQL binary protocol JSONB — version byte 1 и JSON text. Его нельзя подменять внутренними байтами storage codec.

На структурном уровне extraction возвращает одно из состояний `Missing`, `JsonNull`, `Value`. Adapter отдельно преобразует их в SQL NULL или JSON результат. Так сохраняется различие между SQL NULL, JSON null и отсутствующим путём.

## Эскиз native v1

Это предложение, а не утверждённый бинарный ABI. Целые числа little-endian, все смещения относительные и проверяемые. Заголовок документа — 16 байт:

```text
magic[4] = "TJB1" | version:u8=1 | flags:u8 | reserved:u16=0
root_offset:u32 | total_length:u32
```

Заголовок каждого контейнера:

```text
kind:u8 | flags:u8 | count:u32 | directory_bytes:u32 | payload_bytes:u32
```

Объект содержит `count` записей directory, отсортированных по PostgreSQL comparator: длина ключа в UTF-8 байтах, затем беззнаковое побайтовое сравнение. Запись хранит `key_offset:u32, key_len:u32, value_offset:u32, value_len:u32`. Ключи и значения размещаются по одному разу в непрерывном payload. Массив содержит `count + 1` смещений u32, что позволяет сразу получить границы элемента. Вложенные контейнеры — самостоятельные диапазоны данных.

Отсортированный directory даёт гарантированный O(log N) поиск объекта, O(1) индекс массива, O(depth × log Nᵢ) вложенный lookup и O(N) полный обход. Построение объекта из неотсортированных ключей — O(N log N), из уже отсортированного — O(N). Сравнение ключей дополнительно зависит от длины ключа, а материализация результата учитывается отдельно.

Hash directory может дать ожидаемый O(1), но требует keyed hash, ограниченного поведения при коллизиях и сериализации, независимой от hash seed. Он расходует больше места и хуже защищён от атак при неаккуратном дизайне. Текущий прототип использует фиксированный FNV только для микрозамеров и не подходит для production.

Смещения относительны контейнеру для экономии места. Если размер превышает диапазон u32, нужен отдельный вариант с широкими смещениями либо явная ошибка. Прототип проверял лишь небольшие размеры и не реализует широкие смещения. Валидатор обязан проверять magic/version/reserved bits, переполнения, границы и вложенность диапазонов, сортировку ключей, UTF-8, глубину и общую длину до выдачи borrowed slices. Для предложенного формата unsafe не требуется.

## Сложность и компромиссы

| Операция | Последовательная SQLite-compatible кодировка | Предложенный отсортированный directory |
|---|---:|---:|
| Поиск поля объекта | O(N) scan | O(log N) + сравнение байтов ключа |
| Индекс массива | O(N) scan | O(1) |
| Вложенный путь | сумма сканирований выбранных контейнеров | O(depth × log Nᵢ) |
| Полный обход | O(N) | O(N) |
| Построение | O(N) | O(N log N), либо O(N) для готового порядка |
| Обновление | O(байты документа), rewrite/splice | O(байты документа) для непрерывного payload |
| Индексный overhead | отсутствует | 8 байт на поле объекта и 4 байта на границу элемента массива, без учёта выравнивания/allocator |

O(1) для обновлений не заявляется. Для маленьких документов последовательное хранение может быть дешевле directory. Прототип использует адаптивный порог 8 ключей, но он не подтверждён представительными корпусами. Ленивый side index платит полным обходом при первом обращении; тёплые запросы ускоряются за счёт памяти. Нужны ограничение кеша по байтам, корректная инвалидация после mutation и воспроизводимое eviction.

## Доказательства прототипов

В `prototype/src/lib.rs` находятся четыре самостоятельных представления: sorted directory, open-addressed hash directory, adaptive small/large и lazy SQLite side index. **12 тестов проходят**, включая generated lookup matrix размеров 1, 8, 9, 16, 128, обход scalar leaves в 128 детерминированно созданных вложенных документах и 1,000 двухбайтовых мутаций encoded input. Проверяются nested paths, массивы, Unicode keys, misses и четыре layouts. Десять numeric fixtures проверяются round-trip относительно serde. Дополнительные проверки охватывают детерминированность, SQLite first-duplicate behavior, некорректные offsets, malformed hash bucket counts и bytes fixture Turso. Мутации выявили prototype-only SQLite/native tag collision, исправленную layout guards; описание baseline abort / patched pass — `results/prototype-sqlite-tag-collision.md`.

Мутации обнаружили defect только в этом исследовательском prototype: SQLite scalar tag 9 пересекался с native `SEQUENTIAL` object tag и провоцировал попытку аллокации 132 GiB. Layout-specific tag guards исправили проблему. Reproducer и baseline abort / patched pass описаны в `results/prototype-sqlite-tag-collision.md`; это не production Turso finding. Полное malformed-input fuzzing всё ещё не завершено.

Пять отдельных process runs микробенчмарка 1M flat numeric key/value pairs дали такие медианы: sorted directory — 31.89 B/pair, encode 36.54 ms, cold hit 3.60 µs, warm p50 0.151 µs; hash — 57.44 B/pair, encode 128.06 ms, cold hit 3.08 µs, warm p50 0.070 µs; adaptive — 31.89 B/pair, encode 31.87 ms, cold hit 3.50 µs, warm p50 0.151 µs; lazy SQLite-compatible — 16.89 B/pair, encode 26.73 ms, first side-index lookup 306.7 ms, warm p50 0.070 µs. Raw runs в `results/prototype-microbench-repeats.jsonl`; сводка в `results/prototype-microbench-summary.md`. Это standalone synthetic codec workload, не end-to-end PostgreSQL. Полный процесс включал AST и последовательную сборку всех layout; его VmHWM 420–421 MiB не атрибутирован отдельному формату.

В Turso повторный поиск последнего ключа в плоском объекте из 1M полей занял в сохранённом прогоне 10.93 ms для TEXT и 8.10 ms для `jsonb()`. В объекте из 65,536 полей — около 375 и 326 µs. В 1M объекте TEXT занял 18,888,891 байт, JSONB — 16,888,895. Synthetic Telegram Bot API-shaped payload размером 244 байта и пятью путями показал 1.67 µs/document для TEXT и 1.58 µs для JSONB. Все эти результаты получены за один прогон; улучшение не доказывает индексированный lookup.

SQLite 3.54.1 через Python `sqlite3` измерил последний ключ в том же 1M JSON-объекте за 6.27 ms для TEXT и 5.06 ms для JSONB; размер JSONB совпал с Turso fixture. Маленький nested payload занял 0.67 µs/document для TEXT и 0.74 µs для JSONB.

На PostgreSQL 17.6 server-side `->>` по последнему ключу занял около 0.42 µs при 1M элементов после построения объекта за 717 ms; Telegram-shaped workload дал 1.54 µs/document. На временном PostgreSQL 19.0 контейнере — около 0.41 µs lookup после построения за 364 ms, nested workload 0.65 µs/document. Эти major versions не сравнивались контролируемо. PostgreSQL использует PL/pgSQL/server timer, Turso — Rust driver/recursive SQL CTE, SQLite — Python driver. Прямой рейтинг движков из этих чисел делать нельзя. SQLite high-water RSS накапливается в одном процессе и не атрибутирован каждому формату.

Дополнительно использованы публичные `canada.json` и `citm_catalog.json` из зафиксированного serde-rs/json-benchmark commit; атрибуция и SHA находятся в `corpora/public/README.md`. Для каждого корпуса проверялись TEXT и JSONB, 5 повторов по 20 lookups: медиана Turso Canada 421/69 µs (TEXT/JSONB), CITM 182/17.3 µs; SQLite 195/49 µs и 111/9.9 µs. PostgreSQL 19 JSONB warm median ~0.35 µs на обоих путях, а JSON text — ~5.7 ms Canada и ~3.1 ms CITM. Проверялись Canada `$.features[0].properties.name` и CITM `$.performances[0].eventId`; суммы результата совпали в трёх движках. Это ориентировочные engine probes с разными драйверами и языком вызова. PostgreSQL JSONB хранит эти объекты примерно в 2.66 MB/756 KB; SQLite-compatible JSONB — примерно 2.36 MB/431 KB. Каждый текстовый storage size измерен как UTF-8 bytes, не Unicode character count.

## Миграция и совместимость

- Сохранить существующий SQLite JSONB byte format и его версию.
- Native JSONB начинается с отдельного magic и явной версии; вход всегда валидируется.
- Первое использование возможно лишь во временных/оперативных PostgreSQL frontend representations. Persistent storage требует отдельного плана миграции, backup/restore, mixed-version и downgrade поведения, integrity validation и атомарного rewrite.
- PostgreSQL binary protocol преобразуется через его собственный wire format, а не через native storage bytes. Text protocol продолжает передавать JSON text.
- Неизвестную native version отклонять явно, не читать как SQLite JSONB.

## Обязательные gates до интеграции

PostgreSQL 19 runtime был запущен для ограниченной semantics matrix и workload, но не пройдены полный differential operator matrices SQLite/PostgreSQL; независимые reference implementations всех семантик; полноценные property/differential/malformed-input fuzz; полный numeric boundaries, Unicode, escaped keys, duplicates, collisions, nesting/overflow sweep; multi-path и nested workloads на каждом codec; construction/update/serialization; allocator/RSS каждого layout; разнообразный public JSON corpus и репрезентативный PostgreSQL workload replay; Pareto frontier и подтверждение отсутствия регрессии на малых документах; cache invalidation/eviction; полный валидатор и byte-level golden spec. До прохождения gates codec нельзя интегрировать или сохранять в постоянном формате.
