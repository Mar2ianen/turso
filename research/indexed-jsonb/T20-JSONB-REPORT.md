# T20 — Итог исследования JSONB

## Результат

T20 исследован на изолированном чистом upstream worktree `ca7c4b4d8751d6528b57f4c1ed62b4fc3223bfc8`. Production-код и публичный SQLite JSONB формат не менялись. Вывод: текущий SQLite JSONB container последовательно кодирует элементы и не имеет object key directory или array offset table; object lookup и array index требуют сканирования. PostgreSQL frontend на этой версии работает с текстовым JSON для исследованных операторов и не содержит native PostgreSQL JSONB storage representation. Поэтому форматы двух фронтендов должны оставаться раздельными.

Четыре изолированных Rust-прототипа реализованы в `prototype/src/lib.rs`: отсортированный каталог, хеш-каталог с открытой адресацией, адаптивное small/large представление и SQLite-совместимый ленивый side index. **12/12 тестов прототипов пройдены**. Generated matrix проверяет все ключи в объектах размером 1–128, nested paths во всех четырёх вариантах, листья в 128 детерминированно созданных вложенных JSON документов и 1,000 двухбайтовых мутаций encoded input. Numeric round-trip сверяется с serde для 10 значений, включая большие целые, exponent и границы float. Мутационный тест обнаружил tag collision в самом прототипе: SQLite scalar tag интерпретировался как native object, что вызывало запрос аллокации 132 GiB. Разбор теперь ограничен namespace выбранной кодировки; добавлены проверки hash bucket count и размера таблицы до резервирования памяти. Есть baseline FAIL / patched PASS evidence в `results/prototype-sqlite-tag-collision.md`. Это не дефект upstream Turso. В текущем Turso core выполнен релевантный набор JSONB unit tests: **80 passed, 0 failed**. Семантические матрицы вынесены в `results/semantic-matrix.md`; RFC в `rfc/T20-NATIVE-JSONB-RFC.md` предлагает общий слой структурных значений, два независимых semantic adapters и необязательный экспериментальный PostgreSQL codec.

## Измерения

- Синтетические layout microbenchmarks на 4–1M элементов: `results/prototype-microbench-repeats.jsonl` и `results/prototype-microbench-summary.md`. Пять свежих процессов; на 1M пар медиана encode/cold lookup: sorted 36.54 ms/3.60 µs, hash 128.06 ms/3.08 µs, adaptive 31.87 ms/3.50 µs, lazy side index 26.73 ms/306.7 ms. Размеры 31.89 / 57.44 / 31.89 / 16.89 bytes per pair соответственно. Это standalone codec workload, не end-to-end PostgreSQL.
- Turso repeated extraction с TEXT и `jsonb()` одинакового объекта: `results/turso-jsonb-repeated-extract.jsonl`. На 1M членов последний ключ извлекался за 10.93 ms/операцию для TEXT и 8.10 ms для JSONB; бинарный JSONB занял 16,888,895 байт против 18,888,891 байт текста. В том же прогоне синтетический 244-байтовый Telegram Bot API-shaped payload с пятью путями дал 1.67 µs/document для TEXT и 1.58 µs для JSONB (10,000 повторений; хранение JSONB — 214 байт).
- SQLite 3.54.1 baseline на Python `sqlite3`: `results/sqlite-json-bench.jsonl`. Поиск последнего ключа в 1M объекта: 6.27 ms/lookup для TEXT и 5.06 ms для JSONB; байтовый размер совпал с Turso для этих fixtures. Telegram-shaped payload: 0.67 µs/document TEXT и 0.74 µs JSONB. Это не парный драйверный benchmark: SQLite вызывается через Python, Turso через Rust; JSONB Telegram-пример слегка отличается по измерению/размеру среди engines.
- PostgreSQL 17.6 benchmark: `results/postgresql-17.6-jsonb-bench.txt`; 1M ключей построение ~717 ms, lookup ~0.42 µs, Telegram-shaped workload ~1.54 µs/document. PostgreSQL 19.0 во временном контейнере: `results/postgresql-19.0-jsonb-bench.txt`; 1M ключей построение ~364 ms, lookup ~0.41 µs, Telegram-shaped workload ~0.65 µs/document. Условия/версии сборки различаются; сравнение между PG major versions не контролировалось.
- PostgreSQL семантические SQL матрицы исполнены на 17.6 и 19.0: `results/postgresql-17.6-semantics.txt` и `results/postgresql-19.0-semantics.txt`. Проверенные случаи совпали; полного operator differential suite нет.
- Публичные корпуса `canada.json` и `citm_catalog.json` из serde-rs/json-benchmark закреплены commit/SHA в `corpora/public/README.md`. Каждый вариант TEXT/JSONB измерен 5 раз по 20 lookups; сырые результаты SQLite, Turso, PostgreSQL 19 сохранены в `*-public-corpora-bench` файлах. По медиане Turso: Canada 421/69 µs (TEXT/JSONB), CITM 182/17.3 µs; SQLite: 195/49 µs и 111/9.9 µs. PostgreSQL 19 на своём JSONB: тёплые lookups ~0.35 µs для обоих выбранных путей; JSON text `#>>` ~5.7 ms для Canada и ~3.1 ms для CITM. PG JSONB занимает 2,661,882 байта для Canada и 756,268 для CITM; SQLite-compatible JSONB — 2,360,388 и 430,640 байт. Это разные runtime/driver методы, поэтому абсолютные цифры между движками ориентировочные.
- SQLite JSONB byte fixtures сняты непосредственно с Turso: `results/sqlite-jsonb-fixtures.jsonl` и `.hex`.

## Gates и что остаётся недоказанным

T20 **не готов к интеграции**. PostgreSQL 19 проверен ограниченной matrix, но полный operator differential testing SQLite/PostgreSQL/Turso не выполнен. Не выполнены property/differential/malformed-input fuzzing в качестве полноценного fuzz target, полный numeric boundary sweep, cache invalidation/eviction, construction/update/serialization benchmarks на всех layout и allocator/RSS per layout. Есть два public JSON corpus и один маленький synthetic Telegram-shaped payload, но они не образуют представительскую workload distribution. Подготовлена только двухмерная latency/storage проекция; без per-layout RSS полную 3D Pareto frontier построить нельзя (`results/pareto-frontier.md`). Прототип serde-based encoder не сохраняет duplicate JSON keys во всех путях; FNV layout не защищён от adversarial collisions и не является production-кандидатом. RFC намеренно оставляет persistent format экспериментальным.

## Проверки и артефакты

- `results/prototype-tests.txt`: 12 tests passed.
- `results/turso-jsonb-core-tests.txt`: 80 passed, 0 failed.
- `results/pareto-frontier.md`: latency/storage trade-offs и причина, по которой RSS frontier пока отсутствует.
- PostgreSQL workload выполняется внутри `DO` block и не создаёт постоянные таблицы; запрос и сырой вывод сохранены рядом с harness.
- SQLite workload работает в `:memory:` через Python sqlite3. Поле `process_peak_rss_kib` — накопленный high-water mark одного процесса, не per-format RSS.
- `harness/`: самостоятельный Turso JSONB fixture and extraction harness.
- `source/`: точные upstream source snapshots `core/json/jsonb.rs`, `core/json/cache.rs`, `postgres/frontend/functions.rs`, `postgres/frontend/pg_type.rs`.
- `provenance.txt`: commit, toolchain, commands and scope.
- `SHA256SUMS`: checksums of the T20 payload.

No PR, issue, push, production change or persistent experimental encoding was created.
