# T17 — память COUNT(DISTINCT)

Дата исследования: 2026-12-03. Чистый текущий upstream HEAD: `ca7c4b4d8751d6528b57f4c1ed62b4fc3223bfc8`. Отдельный worktree: `/home/arch/turso-nedobot-lab/bench/t17/worktrees/upstream-ca7`; исходники Turso не изменялись. Runner собран с `turso_core` features `baseline,fs`, чтобы `TempStore::Default` не переключался принудительно на memory-only путь. Все данные синтетические.

## Воспроизведение и локализация

Исходную гипотезу о том, что `COUNT(DISTINCT chat_id)` материализует все N входных записей в `ArenaSortableRecord`, на этом HEAD воспроизвести не удалось. На 1M строк с U=1 000 `EXPLAIN QUERY PLAN` выдаёт `SCAN t` и `USE HASH TABLE FOR count(DISTINCT)`. Bytecode содержит `HashClear → OpenRead → Rewind → Column → HashDistinct → AggStep → Next → AggFinal`; `SorterOpen`/`SorterInsert` и ArenaSortableRecord в этом плане отсутствуют.

Релевантный код:

- `core/translate/main_loop/init.rs` создаёт `DistinctCtx` для DISTINCT-агрегата;
- `core/translate/plan.rs` выбирает `DistinctMethod::Hash`, если вход не доказан упорядоченным;
- `core/vdbe/execute.rs::op_hash_distinct` использует hash table и переиспользуемый `distinct_key_values` scratch Vec;
- `core/vdbe/hash_table.rs::insert_distinct` хранит новые ключи, пропускает повторы, а при превышении бюджета запускает spill.

При принудительном доступе `INDEXED BY t_chat_id` на 1M/U=1k план меняется на `SCAN t USING COVERING INDEX t_chat_id`; bytecode сравнивает ключ с предыдущим (`IfNot`/`Ne`) вместо `HashDistinct`. В одном замере запрос занял 30.0 ms против 75.6 ms без индекса; peak RSS 38.0 MiB против около 29 MiB для hash пути. Это единичный диагностический прогон, не парная оценка. Автоматический планировщик обычный запрос всё равно выполняет через table scan + hash table; индекс не выбрал сам.

## Матрица N/U

Вход: `id=1..N`, `chat_id=id % U` (равномерная циклическая последовательность). Для каждого case создавалась БД, отдельно запускался процесс запроса, фиксировались wall/CPU/peak RSS. Это single-run smoke matrix, не пять повторов. Полные исходные строки результатов и stdout сохранены в `results/`.

| N | U | query wall | user CPU | peak RSS |
|---:|---:|---:|---:|---:|
| 10k | 1 | 4.4 ms | 2.5 ms | 19.4 MiB |
| 10k | 10 | 4.2 ms | 2.3 ms | 19.7 MiB |
| 10k | 1k | 4.6 ms | 2.8 ms | 19.8 MiB |
| 10k | N | 5.5 ms | 2.7 ms | 19.3 MiB |
| 100k | 1 | 9.3 ms | 5.3 ms | 19.8 MiB |
| 100k | 10 | 10.4 ms | 8.0 ms | 19.7 MiB |
| 100k | 1k | 12.0 ms | 6.9 ms | 19.8 MiB |
| 100k | 10k | 15.2 ms | 11.6 ms | 20.6 MiB |
| 100k | N | 25.0 ms | 17.5 ms | 32.4 MiB |
| 1M | 1 | 70.7 ms | 61.7 ms | 27.2 MiB |
| 1M | 10 | 73.9 ms | 63.9 ms | 27.7 MiB |
| 1M | 1k | 80.9 ms | 69.4 ms | 29.0 MiB |
| 1M | 100k | 150.4 ms | 142.0 ms | 40.1 MiB |
| 1M | N | 852.9 ms | 785.8 ms | 139.1 MiB |
| 10M | 1 | 641.8 ms | 607.6 ms | 38.5 MiB |
| 10M | 1k | 742.4 ms | 702.2 ms | 39.8 MiB |

Отдельный быстрый sampler `VmHWM`, `RssAnon`, `RssFile` дал для 1M/U=1k: HWM 28.7 MiB, max anonymous 18.1 MiB; 1M/U=1M: HWM 139.4 MiB, max anonymous 122.9 MiB; 10M/U=1k: HWM 40 MiB, max anonymous 23.6 MiB. Это поддерживает вывод, что низкая кардинальность не удерживает payload на каждую строку; peak процесса всё же растёт с чтением/кешированием N, поэтому одних RSS точек недостаточно для доказательства O(U) общего потребления.

High-cardinality важен отдельно: в release hash-table budget 64 MiB, но `HashEntry::size_from_values` оценивает numeric key как 8 байт + hash/rowid 16 байт, не включая Vec capacity/allocator overhead. При U=1M estimated payload порядка 24 MiB и spill threshold ещё не достигнут, тогда как измерено около 123 MiB anonymous RSS. Код прямо называет оценку approximate. Это объясняет часть расхождения между внутренней оценкой и RSS, но source-symbolized allocation profiling на этом хосте пока не сделан. Не следует трактовать 64 MiB как жёсткий предел RSS.

## Проверки

- Результат запроса совпал с ожидаемой кардинальностью U на всех 16 случаях.
- На 1M/U=1k повторный smoke run дал 1 000; время запроса около 0.07 s.
- Запущены существующие unit tests `turso_core::vdbe::hash_table::hashtests::*insert_distinct*`: 5 passed, 0 failed. Они включают spill, duplicates on disk, hash collisions и проверку, что новые ключи не перечитывают spill partition.
- `COUNT(DISTINCT)` не включает NULL в этом плане; широкая differential проверка collations, affinity, integer/real equality, blobs, composite keys, FILTER, GROUP BY, SELECT DISTINCT и ORDER BY не выполнена.

## Итог и незакрытые пункты

Текущий upstream уже применяет hash-dedup для обычного `COUNT(DISTINCT)` и переиспользует scratch для входного ключа; доказательств N-записной сортировочной материализации для этого запроса нет, поэтому production patch не создавался. Существующий covering index открывает streaming ordered-dedup путь, но planner его сам не выбрал в probe.

Подтверждена дополнительная тема для отдельного follow-up: внутренний hash-table budget недооценивает фактический heap при высокой U. Матрица покрывает только INTEGER, циклическое распределение, отдельные N/U пары; отсутствуют randomized/skewed/sorted generation, TEXT/BLOB/NULL/composite semantics, несколько повторов, полный allocation profile, spill-on-high-U performance и differential fuzz. Release gate T17 поэтому не полный. Диагностические build/results локальны; публикации и patch нет.
