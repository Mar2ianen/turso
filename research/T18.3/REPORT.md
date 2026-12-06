# T18.3 — k-way merge результатов composite Top-K

В `CompositeTopDocs::merge_fruits` заменены flatten всех сегментных результатов в один `Vec`, полная сортировка и последующий `truncate(K)` на k-way merge уже отсортированных сегментных списков. Merge использует heap с текущим элементом каждого сегмента и прекращает чтение после выдачи K результатов.

- Дополнительная структура merge: `O(S + K)` с учётом выходного списка; время merge: `O(K log S)`.
- Ранее существовавший дополнительный вектор размера до `S*K` и его сортировка больше не создаются.
- Tantivy всё ещё материализует segment top-K до `merge_fruits`, поэтому общий объём входных результатов остаётся `O(S*K)`. Это не глобальный collector с общей памятью `O(K)`.
- Composite collector по-прежнему обходит scorer и не доказывает сохранение BlockWAND pruning.
- Проверен узкий collector unit-test набор: 24 FTS tests прошли. `cargo fmt --check` и `git diff --check` прошли.
- Изменения остаются в локальном исследовательском worktree, production не затрагивали.

Patch: `T18.3.patch.diff` (cumulative diff worktree от его базовой ревизии). Тесты не покрывают SQL planner pushdown, таблицу с пользовательским столбцом `rowid`, RuBQ workload или эквивалентность `doc_id TEXT PRIMARY KEY` и SQLite rowid. Эти gates остаются открытыми.
