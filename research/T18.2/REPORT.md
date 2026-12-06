# T18.2 — условный composite Top-K prototype

Изолированный worktree от чистого `7097e83829b3d8c0dfc8fef851f51f28bf653c2a`. Новый query pattern объявляет `ORDER BY score DESC, rowid ASC LIMIT ?` и включает composite collector только для этого pattern. Остальные score-only запросы продолжают идти через `TopDocs::order_by_score()`. Композитный collector держит bounded heap K, сравнивает score, signed rowid ASC и детерминированный DocAddress. Ошибки fast field и отсутствующего rowid возвращаются как query error; новых `expect()` нет.

Регрессионный тест проверяет равные score через несколько segments и ожидает `[-7, 7]`; score-only путь отдельно остаётся двухрезультатным. Также проверяется, что composite SQL pattern находится перед score-only pattern. `cargo test ... index_method::fts::tests::` прошёл 24 теста; `cargo fmt --all` и `git diff --check` прошли. Diff — `T18.2.patch.diff`.

## Открытые ограничения

- Исходный RuBQ harness создаёт `doc_id TEXT PRIMARY KEY` и сортирует по `doc_id`, а не по SQLite `rowid`. Эти ключи не равны. Новый pattern rowid не закрывает исходную текстовую tie-order workload; нужен collector с doc_id fast field или точное доказательство эквивалентности.
- Tantivy custom collector обходит scorer для всех совпадений; score-only fast path сохранён, но composite path не сохраняет BlockWAND/score pruning. Нужен замер на RuBQ и алгоритм threshold/tie expansion либо другая pruning-aware реализация.
- Полный SQL-level planner pushdown и RuBQ benchmark не выполнялись; unit test проверяет pattern SQL и сам collector отдельно.

Это прототип интеграционного направления, не готовая performance contribution и не решение исходного RuBQ regression.
