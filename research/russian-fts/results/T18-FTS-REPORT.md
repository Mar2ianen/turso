# T18 — локализация overhead FTS

Дата: 2026-12-03. Исследование выполнено локально на PC в отдельном worktree и по публичному набору mteb/RuBQRetrieval (ревизия `807ad9cf7faa4a35149a8c26d9f4033547aa9a19`, 56 826 документов, 1 692 запроса, 2 845 qrels). Исходные тексты корпуса и запросов в пакет не включены; указаны SHA-256 и публичные ID запросов/документов.

## Версии и воспроизводимость

- Turso worktree: `/home/arch/turso-nedobot-lab/bench/t18/worktrees/upstream-7097`, чистый upstream `7097e83829b3d8c0dfc8fef851f51f28bf653c2a`.
- Чтобы одинаково исследовать русский Snowball analyzer, worktree получил уже отправленный на ревью diff токенизатора `ru_stem` (не новый production patch). Дополнительно применена временная диагностическая инструментация `T18_FTS_PROFILE` в `core/index_method/fts/mod.rs`; она не предназначена для production.
- Tantivy standalone использует тот же `SimpleTokenizer → LowerCaser → Russian Snowball Stemmer`, поля с positions/frequencies, OR QueryParser для тех же экранированных терминов, top-K=100. Раннеры и Cargo.lock сохранены в `source/` и `harness/`.
- Сырые результаты каждого запроса, top-100 ID/score, latency, qrels-метрики, хеши входов: `t18-turso-scores.jsonl` и `t18-tantivy-scores-exact-parser.jsonl` в корне этого каталога.

## Главный результат: вторичный ключ выключает Top-K pushdown

Исторический запрос Turso с `ORDER BY fts_score DESC, doc_id LIMIT 100` имеет p50 22.588 ms и p95 28.541 ms на полном RuBQ-наборе. EXPLAIN показывает `USE TEMP B-TREE FOR ORDER BY`; FTS cursor получает `limit=56826` (весь корпус), после чего SQL сортирует кандидатов.

Контролируемый probe на одном и том же запросе показал:

| Запрос | План | FTS effective limit | p50 |
|---|---|---:|---:|
| `ORDER BY score DESC LIMIT 100` | FTS Top-K | 100 | 0.545 ms |
| `ORDER BY score DESC, doc_id LIMIT 100` | FTS + временный B-tree | 56 826 | 15.945 ms |
| `fts_match(...) LIMIT 100` | FTS Top-K | 100 | 0.334 ms |

Это объясняет основной фактор прежней 28–49× разницы. Это не доказательство, что внешний SQL overhead равен нулю: оно показывает, что сравниваемые планы выполняют разный объём работы. Время внутри `query_start` для streaming-пути в профиле обычно около 25–55 μs; основная стоимость находится после возврата cursor при продвижении по совпадениям и SQL-сортировке/материализации. Не менять semantics tie-breaking ради скорости.

## Сопоставление Tantivy при согласованном анализаторе и QueryParser

Для 1 692 запросов, score-only Top-K:

| Движок | p50 | p95 | p99 | Полное время запросов |
|---|---:|---:|---:|---:|
| Turso FTS | 0.6145 ms | 1.0797 ms | 1.4440 ms | 1.162 s |
| standalone Tantivy | 0.4824 ms | 1.1204 ms | 1.6194 ms | 0.910 s |

На этом workload остаточная разница мала по сравнению с историческими 28–49×: p50 Turso примерно в 1.27× выше, а p95/p99 не хуже standalone в этом прогоне. Это один парный набор измерений, а не оценка variance между повторными прогонами.

На всех 1 692 query IDs результаты и score сравнивались попарно. Среди 169 088 общих doc-score пар абсолютное отличие score: p50=0, p95=9.5e-7, максимум=7.63e-6; все меньше 1e-5. Полный порядок top-100 совпадает для 509/1 692 запросов; top-10 — для 1 618/1 692. Остальные различия связаны в основном с tie ordering и малой float-разницей. Метрики качества практически одинаковы:

| Метрика | Turso | Tantivy |
|---|---:|---:|
| hit@10 | 0.62943 | 0.62943 |
| MRR@10 | 0.36583 | 0.36554 |
| NDCG@10 | 0.36374 | 0.36364 |
| recall@10 | 0.51120 | 0.51120 |
| recall@100 | 0.76280 | 0.76220 |

Score-only запросы не задают явный tie-break по `doc_id`, поэтому совпадение ID на равных score не является контрактом. Исторический запрос с tie-break требует проверить и точно определить порядок ties на уровне обоих движков прежде, чем объявлять exact ranking equivalence.

## Диагностическая инструментация и ограничение CPU-профиля

Временные логи размечают получение Searcher, настройку/парсинг parser, построение веса/счётчиков, первый advance и TopDocs. Probe сохраняет планы и latency. Источники находятся в `source/mod.rs`, `source/probe.rs`; полный профиль — `results/t18-turso-profile2.log`, сравнение планов — `results/t18-topk-probe.log`.

Символьный CPU sampling через `perf record` не прошёл: на PC `perf_event_paranoid=2`, доступ к sampling events запрещён (`Operation not permitted`), в том числе для `cpu-clock`. `perf stat` для части аппаратных счётчиков доступен, но не даёт source-symbolized call graph. Настройки хоста не менялись. Поэтому VDBE dispatch, отдельные fts_match/fts_score вызовы, materialization, B-tree lookups, allocations, RSS и CPU time пока не разложены по символам/фазам. Не утверждается, что поиск/scoring точно не повторяется: это требует счётчиков вызовов на уровне VM.

## Дифференциальная проверка и дальнейшие gates

Проведено полное сравнение top-100 IDs/scores и качества на RuBQ для согласованных analyzer/query parser. Подтверждена причинная роль Top-K pushdown отдельным EXPLAIN+timing probe. Остальные требуемые оси — фильтры, joins, OFFSET/LIMIT, update/delete, транзакции/snapshots, rebuild/reopen, synthetic workloads с разной селективностью, allocations/RSS/instructions и exact tie-breaking — ещё не закрыты. Source-symbolized profiling заблокирован ограничениями host perf. Это исследовательский отчёт с подтверждённым узким выводом, а не завершённый полный P3/P4 gate.

Production-код не менялся, bottleneck patch не создан: сначала нужно выбрать семантически корректный дизайн для детерминированного tie-breaking, который позволит ограничить Top-K, и инструментировать оставшуюся стоимость VDBE.
