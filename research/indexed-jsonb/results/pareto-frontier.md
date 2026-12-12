# Pareto-анализ исследованных layout

## Формат-прототипы: 1M object key/value pairs

Оси здесь — serialized bytes/pair и first lookup latency. Это только двухмерная проекция: process high-water RSS на формат отдельно не атрибутирован.

| Layout | Bytes/pair | First hit µs | Encode ms | Место на этой проекции |
|---|---:|---:|---:|---|
| Adaptive | 31.89 | 3.50 | 31.87 | компромисс по месту и холодному lookup; доминирует sorted в этом прогоне |
| Hash | 57.44 | 3.08 | 128.06 | самая низкая cold latency, самая высокая цена по размеру/build |
| SQLite lazy side index | 16.89 | 306,682 | 26.73 | минимальный serialized size; цена полного прохода при первом lookup |
| Sorted | 31.89 | 3.60 | 36.54 | в этой выборке проиграл adaptive по median latency/build при том же размере |

При этих двух осях видны три разных trade-off: adaptive, hash и lazy. Эта frontier не учитывает hostile hash attacks, mutation/update, allocator RSS и стоимость side-index lifetime. Hash остаётся только экспериментом из-за фиксированного FNV.

Для массивов из 1M значений indexed layouts занимают одинаково 14,888,900 bytes и дают O(1) индексирование; lazy sequential layout занимает 6,888,895 bytes, но первое построение side-index требует примерно 1.35–1.47 ms. И здесь storage/cold-access компромисс виден, но per-layout RSS не измерен.

## Сторонние корпуса: storage amplification

Сравниваем serialized/container bytes с исходным UTF-8 input; PostgreSQL `pg_column_size` включает его внутренний формат. Значения из публичных `canada.json` и `citm_catalog.json`.

| Corpus | Raw bytes | Turso/SQLite JSONB bytes | Turso/SQLite amplification | PostgreSQL 19 JSONB bytes | PostgreSQL amplification |
|---|---:|---:|---:|---:|---:|
| Canada | 2,251,051 | 2,360,388 | 1.049× | 2,661,882 | 1.183× |
| CITM catalog | 1,727,204 | 430,640 | 0.249× | 756,268 | 0.438× |

Документное форматирование влияет на объём: Canada почти compact, CITM содержит много пробелов. Эти две точки не задают общую storage-amplification модель.

## Почему полной frontier нет

T20 просил Pareto по latency, memory и storage. В пяти повторных prototype runs измерен `VmHWM` целого процесса (420,428–420,884 KiB), который одновременно держал AST и по очереди строил все layouts. Пиковая память отдельных layout неизвестна; поэтому нельзя честно ранжировать memory axis или утверждать 3D Pareto frontier. Это остаётся открытой измерительной задачей.
