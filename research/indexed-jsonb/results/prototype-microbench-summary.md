# Повторные замеры layout-прототипов

Пять отдельных process runs; source matrix and raw JSONL in `prototype-microbench-repeats.jsonl`. Значения ниже — медианы между пятью запусками; каждый запуск прогонял шесть container sizes и четыре layouts. Время — release binary на PC. `cold_hit` включает создание side index для SQLite lazy layout; размер — serialized bytes без allocator overhead.

## Плоский объект из 1M пар

| Layout | Bytes/pair | Encode ms | Cold hit µs | Cold miss µs | Warm hit p50 µs | Warm hit p95 µs |
|---|---:|---:|---:|---:|---:|---:|
| Sorted directory | 31.89 | 36.54 | 3.60 | 4.13 | 0.151 | 0.161 |
| Hash directory | 57.44 | 128.06 | 3.08 | 1.47 | 0.070 | 0.071 |
| Adaptive | 31.89 | 31.87 | 3.50 | 3.25 | 0.151 | 0.170 |
| SQLite lazy side index | 16.89 | 26.73 | 306,682 | 292,963 | 0.070 | 0.080 |

Hash layout сокращает измеренную lookup latency ценой примерно 1.8× serialized bytes и 3.5× encode time относительно sorted; lazy layout экономит место, но первый запрос строит полный индекс и занимает сотни миллисекунд. Это trade-off, а не победа одного layout. Набор чисел не учитывает allocator overhead per layout, mutation, сериализацию отдельно и cache lifecycle.

## Массив из 1M значений

Все три indexed layouts занимают 14,888,900 bytes и получают прямой индекс последнего элемента; lazy sequential layout занимает 6,888,895 bytes, но при первом доступе строит offset side index. По повторным raw runs первый lazy lookup находился примерно в диапазоне 1.2–1.5 ms, warm access — около 0.2 µs. Массива 1M элементов достаточно, чтобы показать storage/first-access trade-off; это не замена полному Pareto по RSS.

## RSS

`run_prototype_bench_repeats.py` измеряет `/proc/<pid>/status:VmHWM` в пяти отдельных процессах. Полный процесс, включающий map/AST и последовательную сборку всех layout, достиг 420,428–420,884 KiB. Значение нельзя приписать отдельному формату или считать overhead кодировки.

Малые размеры, остальные percentiles, массивы и все повторные сырые строки остаются в JSONL.
